// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Only the text after each grep row's `file:line:` prefix is editable.
//! Apply each file's edits as one undo group. Refuse rows whose source text has changed.
//! On interrupt, refuse unapplied rows and leave unsaved files modified.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, ColumnUnit, ItemKey, Pos, Prio, Version};
use ned_core::buffer::{Buffer, BufferFlags};
use ned_core::command::args::cancellable;
use ned_core::cx::{ReadCx, Reentrant};
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::{Caps, Origin};
use ned_core::editor::Editor;
use ned_core::files::save::{EditedFile, save_batch};
use ned_core::files::visit::{self, Loaded, resolve_path};
use ned_core::list::{
    CommitReport, EditPolicy, EditTarget, FieldEdit, FieldSpec, FileRef, Item, LocPos, Target, editable,
    line_targets::{LineTargets, mapped_line},
};
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx};
use ned_platform::fs::Stat;
use ned_text::{ChangeSet, PreparedChange, Text};

use super::export;

ned_core::declare_options! {
    /// Whether committing the edits of a grep buffer saves the files they changed.
    pub AUTO_SAVE: bool = "grep.auto_save", default true, scopes GLOBAL | MODE | PROJECT | BUFFER;
}

const CANCELLED: &str = "The commit was cancelled";

const PLAN_SLICE: usize = 4096;

pub(crate) struct ResultsEdit {
    list: BufferId,
}

impl ResultsEdit {
    pub(crate) fn new(list: BufferId) -> Self {
        Self { list }
    }
}

impl EditTarget for ResultsEdit {
    fn fields(&self, cx: &ReadCx<'_>, buf: BufferId) -> Vec<FieldSpec> {
        fields(cx.editor(), buf)
    }

    fn policy(&self) -> EditPolicy {
        EditPolicy::OnCommit
    }

    fn commit(&self, cx: AsyncCx, edits: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport> {
        Box::pin(commit(cx, self.list, edits))
    }

    fn ended(&self, cx: &mut Cx<'_>, list: BufferId) {
        renumber(cx, list);
    }
}

pub(crate) fn row_location(item: &Item) -> Option<(&Path, u32)> {
    match &item.target {
        Some(Target::Location {
            file: FileRef::Path(path),
            at: LocPos::LineCol { line, .. },
            ..
        }) if *line > 0 => Some((path, *line)),
        _ => None,
    }
}

/// Wait for the export to finish so no rows arrive outside the edit session.
fn fields(ed: &Editor, buf: BufferId) -> Vec<FieldSpec> {
    let Some(b) = ed.buffers.get(buf).filter(|_| export::is_complete(ed, buf)) else {
        return Vec::new();
    };
    let mut field = row_fields(b.text());
    b.items
        .iter()
        .filter_map(|(key, range, item)| {
            let (_, line) = row_location(item)?;
            Some(FieldSpec::new(field(range, line)?, Some(key)))
        })
        .collect()
}

/// Consecutive items usually share a rope chunk.
fn row_fields(text: &Text) -> impl FnMut(Range<Pos>, u32) -> Option<Range<Pos>> + '_ {
    let (mut chunk, mut start) = ("", 0);
    move |prefix, line| {
        if prefix.start < start || prefix.start >= start + chunk.len() {
            (chunk, start, ..) = text.rope().get_chunk_at_byte(prefix.start)?;
        }
        if let Some((row, _)) = chunk.get(prefix.start - start..)?.split_once('\n') {
            let row = row.strip_suffix('\r').unwrap_or(row);
            row_number(row.get(..prefix.len())?, line)?;
            return Some(prefix.end..prefix.start + row.len());
        }
        // A row crossing a chunk boundary or an unterminated last row.
        let row = text.line_range(text.line_of(prefix.start));
        row_number(&text.get_slice(prefix.clone())?.to_cow(), line)?;
        (prefix.end <= row.end).then_some(prefix.end..row.end)
    }
}

/// `Binary file … matches` also links to a line but has no line text to edit.
fn row_number(prefix: &str, line: u32) -> Option<Range<usize>> {
    let rest = prefix.strip_suffix(':')?;
    let rest = rest.trim_end_matches([' ', '\t']);
    let before = rest.trim_end_matches(|c: char| c.is_ascii_digit());
    let names_line = rest[before.len()..].parse::<u32>().is_ok_and(|n| n == line);
    (names_line && before.trim_end_matches([' ', '\t']).ends_with([':', '\0']))
        .then_some(before.len()..rest.len())
}

#[derive(Debug)]
struct RowEdit {
    field: usize,
    item: ItemKey,
    line: u32,
    same_line: Option<bool>,
    old: Arc<str>,
    new: Arc<str>,
}

/// The unedited list shares its rope across all files in the commit.
#[derive(Default)]
pub(super) struct OriginalRows {
    text: Text,
    lines: Vec<(u32, Range<Pos>)>,
    context: Vec<(u32, Arc<str>)>,
}

impl OriginalRows {
    /// A refinement hides the other hits, but they still help identify a moved duplicate.
    pub(super) fn other_hits(buffer: &Buffer, hit: &Item) -> Option<Arc<Self>> {
        let (path, selected) = row_location(hit)?;
        let mut field = row_fields(buffer.text());
        let lines: Vec<_> = buffer
            .items
            .iter()
            .filter_map(|(_, prefix, item)| {
                let (file, line) = row_location(item)?;
                (file == path && line != selected).then_some(())?;
                Some((line, field(prefix, line)?))
            })
            .collect();
        let context: Vec<_> = export::context(buffer)
            .iter()
            .filter(|row| row.path == path)
            .map(|row| (row.line, Arc::clone(&row.text)))
            .collect();
        (!lines.is_empty() || !context.is_empty()).then(|| {
            Arc::new(Self {
                text: buffer.text().clone(),
                lines,
                context,
            })
        })
    }

    fn rows(&self) -> impl Iterator<Item = (u32, Cow<'_, str>)> {
        self.lines
            .iter()
            .map(|(line, range)| (*line, self.text.slice(range.clone()).to_cow()))
            .chain(
                self.context
                    .iter()
                    .map(|(line, text)| (*line, Cow::Borrowed(&**text))),
            )
    }

    /// Without an anchor, a duplicate at its old number is ambiguous once any row
    /// in this file has moved. Check the other rows even if only one was edited.
    fn ambiguous<'a>(
        &self,
        hidden: Option<&Self>,
        text: &Text,
        rows: &'a [RowEdit],
        cancel: &CancelToken,
    ) -> HashSet<&'a str> {
        let mut ambiguous = HashSet::new();
        if rows.iter().all(|r| r.same_line.is_some()) {
            return ambiguous;
        }
        let hits = || std::iter::once(self).chain(hidden).flat_map(Self::rows);
        let stale = hits().any(|(line, original)| {
            cancel.is_cancelled()
                || line > text.line_count()
                || text.slice(text.line_range(line - 1)).to_cow() != original
        });
        if stale {
            let wanted: HashSet<&str> = rows
                .iter()
                .filter(|r| r.same_line.is_none())
                .map(|r| &*r.old)
                .collect();
            // A deletion can leave just one copy. Count distinct source lines
            // in both versions, ignoring repeated hits on the same line.
            let mut seen = HashMap::new();
            for (line, value) in hits() {
                if cancel.is_cancelled() || wanted.len() == ambiguous.len() {
                    break;
                }
                if let Some(&s) = wanted.get(value.as_ref())
                    && seen.insert(s, line).is_some_and(|other| other != line)
                {
                    ambiguous.insert(s);
                }
            }
            seen.clear();
            for line in 0..text.line_count() {
                if cancel.is_cancelled() || wanted.len() == ambiguous.len() {
                    break;
                }
                let value = text.slice(text.line_range(line)).to_cow();
                if let Some(&s) = wanted.get(value.as_ref())
                    && seen.insert(s, line).is_some()
                {
                    ambiguous.insert(s);
                }
            }
        }
        ambiguous
    }
}

struct FileEdits {
    path: PathBuf,
    searched: Stat,
    shown: Arc<str>,
    rows: Vec<RowEdit>,
    original: OriginalRows,
}

struct Source {
    file: EditedFile,
    opened: bool,
    edits: FileEdits,
}

type Refused = Vec<(usize, Arc<str>)>;

fn refusing<'r>(rows: &'r [RowEdit], why: &str) -> impl Iterator<Item = (usize, Arc<str>)> + 'r {
    let why: Arc<str> = Arc::from(why);
    rows.iter().map(move |row| (row.field, Arc::clone(&why)))
}

async fn commit(core: AsyncCx, list: BufferId, edits: Vec<FieldEdit>) -> CommitReport {
    let mut report = CommitReport::default();
    let cancel = core
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel);
    let _interrupt = core.keep_interruptible(&cancel);
    let files = match plan(&core, list, &edits, &mut report.rejected).await {
        Ok(files) => files,
        Err(err) => {
            let why: Arc<str> = Arc::from(err.to_string());
            report.rejected = edits.iter().map(|e| (e.field, Arc::clone(&why))).collect();
            return report;
        }
    };
    let sources = open_all(&core, files, &cancel, &mut report.rejected).await;
    let mut opened = Vec::new();
    let mut changed = Vec::new();
    let mut before = HashMap::new();
    let mut after = HashMap::new();
    for Source {
        mut file,
        opened: created,
        edits,
    } in sources
    {
        if created {
            opened.push(file.buffer);
        }
        let searched = (edits.path.clone(), edits.searched.clone());
        let (applied, refused) = apply(&core, list, &mut file, edits, &cancel).await;
        report.applied += applied.len();
        if !applied.is_empty() {
            before.insert(file.buffer, searched);
            // The line shifts below describe the text before any save hooks run.
            let _ = core.update(|cx| {
                let ed = cx.editor();
                ed.flush(file.buffer);
                if let Some(b) = ed.buffers.get(file.buffer).filter(|b| file.current(b)) {
                    after.insert(file.buffer, (file.version, b.text().clone()));
                }
            });
            changed.push((file, applied));
        }
        report.rejected.extend(refused);
    }
    let save = core.read(|r| saves(r.editor(), list)).unwrap_or(false);
    if save {
        let _batch = core.update(|cx| save_batch(cx.editor())).ok();
        let written = report
            .save_files(&core, changed.clone(), &cancel, "grep.save")
            .await;
        let _ = core.update(|cx| advance_sources(cx.editor(), list, &before, written));
    }
    let check_names = !report.unsaved.is_empty() || edits.iter().any(|e| e.new.contains('\n'));
    let identities = result_files(&core, list, check_names, &changed, &cancel).await;
    let _ = core.update(|cx| {
        if let Some(files) = identities {
            plan_numbers(cx.editor(), list, &edits, &changed, &after, &files);
        }
        if save {
            for &b in &opened {
                visit::close_unused(cx.editor(), b);
            }
        }
        // The echo area shows only counts, so keep the reasons in Messages.
        for (_, why) in &report.rejected {
            cx.editor().message(Arc::clone(why));
        }
    });
    report
}

/// An atomic save can change the file ID. Advance aliases from the write
/// receipt, even if a watcher has already reported a subsequent replacement.
fn advance_sources(
    ed: &mut Editor,
    list: BufferId,
    before: &HashMap<BufferId, (PathBuf, Stat)>,
    written: Vec<(BufferId, Stat)>,
) {
    let Some(out) = crate::buffer::output_mut(ed, list) else {
        return;
    };
    let mut saved = HashMap::new();
    for (buffer, stat) in written {
        let Some((path, old)) = before.get(&buffer) else {
            continue;
        };
        if let Some(id) = old.id {
            saved.insert(id, (old, stat));
        } else if let Some(source) = out.sources.get_mut(path).filter(|s| s.is_unchanged(old)) {
            // Without a file ID, a matching timestamp and size cannot prove aliasing.
            *source = stat;
        }
    }
    if !saved.is_empty() {
        for old in out.sources.values_mut() {
            if let Some((before, new)) = old.id.and_then(|id| saved.get(&id))
                && old.is_unchanged(before)
            {
                *old = new.clone();
            }
        }
    }
}

/// Compute shifts while the source files are open. The list stays locked until `ended`.
struct NewNumbers {
    labels: ChangeSet,
    moved: Vec<(ItemKey, Option<u32>)>,
    sources: HashSet<BufferId>,
}

#[derive(PartialEq, Eq, Hash)]
enum Identity {
    File(ned_platform::fs::FileId),
    Canonical(PathBuf),
    OtherHost,
}

impl Identity {
    /// A save can replace the inode. Use the binding updated by the write,
    /// since an alias used for the edit may now point to another file.
    fn bound(ed: &mut Editor, file: &EditedFile) -> Option<Self> {
        ed.flush(file.buffer);
        let source = ed.buffers.get(file.buffer).filter(|b| file.still_visits(b))?;
        let binding = source.file.as_ref()?;
        match binding.stat.as_ref().and_then(|s| s.id) {
            Some(id) => Some(Self::File(id)),
            None => binding.canonical.clone().map(Self::Canonical),
        }
    }
}

fn stale(ed: &mut Editor, file: &EditedFile) -> bool {
    ed.flush(file.buffer);
    ed.buffers.get(file.buffer).is_none_or(|b| !file.current(b))
}

/// An untouched row can name an edited file through a different directory or hard link.
/// Resolve each distinct name once if lines may have moved or a save failed.
async fn result_files(
    core: &AsyncCx,
    list: BufferId,
    check_names: bool,
    changed: &[(EditedFile, Vec<usize>)],
    cancel: &CancelToken,
) -> Option<HashMap<PathBuf, Identity>> {
    let (dir, paths) = core
        .update(|cx| {
            let ed = cx.editor();
            if changed.is_empty() || (!check_names && !changed.iter().any(|(file, _)| stale(ed, file))) {
                return None;
            }
            ed.flush(list);
            let b = ed.buffers.get(list)?;
            let paths: HashSet<_> = b
                .items
                .iter()
                .filter_map(|(_, _, item)| row_location(item).map(|(p, _)| p))
                .collect();
            Some((
                b.dir.clone(),
                paths.into_iter().map(Path::to_owned).collect::<Vec<_>>(),
            ))
        })
        .ok()??;
    let vfs = &core.services().vfs;
    let mut files = HashMap::new();
    for chunk in paths.chunks(PLAN_SLICE) {
        // A local edit must not connect to a host named in another row.
        let mut names = Vec::new();
        let mut full = Vec::new();
        for path in chunk {
            let absolute = resolve_path(&dir, path);
            if ned_platform::fs::ssh::same_host(&dir, &absolute) {
                names.push(path);
                full.push(absolute);
            } else {
                files.insert(path.clone(), Identity::OtherHost);
            }
        }
        if full.is_empty() {
            continue;
        }
        let stats = if cancel.is_cancelled() {
            None
        } else {
            cancellable(cancel, vfs.stat_many(full.clone())).await.ok()
        };
        let Some(stats) = stats else {
            // Interrupted lookups say nothing about which files disappeared.
            // Use the search and save receipts to map rows without more I/O.
            // A later commit still checks each file against its receipt in open().
            core.read(|r| {
                if let Some(out) = crate::buffer::output(r.editor(), list) {
                    for (path, absolute) in names.into_iter().zip(full) {
                        if let Some(id) = out.sources.get(&absolute).and_then(|stat| stat.id) {
                            files.insert(path.clone(), Identity::File(id));
                        }
                    }
                }
            })
            .ok()?;
            continue;
        };
        for ((path, absolute), stat) in names.into_iter().zip(full).zip(stats) {
            let Some(stat) = stat else { continue };
            let identity = match stat.id {
                Some(id) => Identity::File(id),
                None if cancel.is_cancelled() => continue,
                None => {
                    let Ok(Ok(real)) = cancellable(cancel, vfs.canonicalize(&absolute)).await else {
                        continue;
                    };
                    Identity::Canonical(real)
                }
            };
            files.insert(path.clone(), identity);
        }
    }
    Some(files)
}

fn plan_numbers(
    ed: &mut Editor,
    list: BufferId,
    edits: &[FieldEdit],
    changed: &[(EditedFile, Vec<usize>)],
    after: &HashMap<BufferId, (Version, Text)>,
    files: &HashMap<PathBuf, Identity>,
) {
    let mut sources = HashMap::new();
    let mut unresolved = false;
    let mut invalid = HashSet::new();
    for (file, _) in changed {
        let Some(identity) = Identity::bound(ed, file) else {
            unresolved = true;
            continue;
        };
        if let Some(other) = sources.insert(identity, file.buffer) {
            invalid.extend([file.buffer, other]);
        }
    }
    ed.flush(list);
    let Some(buffer) = ed.buffers.get(list) else {
        return;
    };
    let applied: HashMap<_, _> = changed
        .iter()
        .flat_map(|(file, fields)| fields.iter().map(move |&field| (field, file.buffer)))
        .collect();
    let mut moved_names = HashSet::new();
    let mut shifts = HashMap::<BufferId, Vec<(u32, u32)>>::new();
    for edit in edits {
        let item = edit.item.and_then(|key| buffer.items.get(key));
        let (Some(&source), Some((path, line))) = (applied.get(&edit.field), item.and_then(row_location))
        else {
            continue;
        };
        if files.get(path).and_then(|id| sources.get(id)) != Some(&source) {
            moved_names.insert(path);
        }
        // A field replaces one line without its terminator.
        let added = edit.new.matches('\n').count() as u32;
        if added != 0 {
            shifts.entry(source).or_default().push((line, added));
        }
    }
    for changes in shifts.values_mut() {
        changes.sort_unstable();
        let mut total = 0;
        for (_, added) in changes {
            total += *added;
            *added = total;
        }
    }
    let mut labels = ChangeSet::builder(buffer.text().len());
    let mut moved = Vec::new();
    let mut renumbered = HashSet::new();
    for (key, prefix, item) in buffer.items.iter() {
        let Some((path, line)) = row_location(item) else {
            continue;
        };
        let Some(identity) = files.get(path).filter(|_| !moved_names.contains(path)) else {
            moved.push((key, None));
            continue;
        };
        if *identity == Identity::OtherHost {
            continue;
        }
        let Some(source) = sources.get(identity) else {
            if unresolved {
                moved.push((key, None));
            }
            continue;
        };
        if invalid.contains(source) {
            moved.push((key, None));
            continue;
        }
        let changes = shifts.get(source).map_or(&[][..], Vec::as_slice);
        let count = changes.partition_point(|&(at, _)| at < line);
        let shift = if count == 0 { 0 } else { changes[count - 1].1 };
        let next = line.checked_add(shift).and_then(|shifted| {
            let (version, text) = after.get(source)?;
            mapped_line(ed.buffers.get(*source)?, *version, text, shifted)
        });
        if next == Some(line) {
            continue;
        }
        // A save hook can shift rows even when no edited field added a newline.
        renumbered.insert(*source);
        let start = prefix.start;
        let label = buffer.text().get_slice(prefix);
        let digits = label.and_then(|s| row_number(&s.to_cow(), line));
        let next = digits.zip(next).map(|(range, next)| {
            labels.replace(start + range.start..start + range.end, &next.to_string());
            next
        });
        moved.push((key, next));
    }
    if !moved.is_empty()
        && let Some(buffer) = ed.buffers.get_mut(list)
    {
        buffer.ext.insert(NewNumbers {
            labels: labels.build(),
            moved,
            sources: renumbered,
        });
    }
}

fn renumber(cx: &mut Cx<'_>, list: BufferId) {
    let ed = cx.editor();
    ed.flush(list);
    let Some(buffer) = ed.buffers.get_mut(list) else {
        return;
    };
    let Some(NewNumbers {
        labels,
        moved,
        sources,
    }) = buffer.ext.remove::<NewNumbers>()
    else {
        return;
    };
    let updated = if labels.is_empty() {
        false
    } else {
        let change = PreparedChange::from_edits(buffer.text(), buffer.version(), labels);
        cx.edit_with(list, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .and_then(|mut tx| tx.apply_prepared(change))
            .is_ok()
            && commit_buffer(cx, list).is_some()
    };
    // Command output caches visits by coordinate. Exports keep their separate
    // item anchors through a change of labels.
    ned_core::list::target::release_anchors(cx.editor(), list, |b| sources.contains(&b));
    let Some(buffer) = cx.editor().buffers.get_mut(list) else {
        return;
    };
    for (key, next) in moved {
        let Some(item) = buffer.items.get_mut(key) else {
            continue;
        };
        // Never let a stale number authorize another edit of an identical line.
        let Some(next) = next.filter(|_| updated) else {
            item.target = None;
            continue;
        };
        if let Some(Target::Location { at, end, .. }) = &mut item.target {
            for pos in std::iter::once(at).chain(end) {
                if let LocPos::LineCol { line, .. } = pos {
                    *line = next;
                }
            }
        }
    }
}

/// Aliases of one file must share a single change.
async fn open_all(
    core: &AsyncCx,
    files: Vec<FileEdits>,
    cancel: &CancelToken,
    refused: &mut Refused,
) -> Vec<Source> {
    let mut sources: Vec<Source> = Vec::new();
    let mut by_buffer: HashMap<BufferId, usize> = HashMap::new();
    for edits in files {
        match open(core, &edits, cancel).await {
            Ok((mut file, opened)) => {
                if let Some(known) = by_buffer.get(&file.buffer).and_then(|&at| sources.get_mut(at)) {
                    known.file.include(&edits.path);
                    known.edits.rows.extend(edits.rows);
                    known.edits.original.lines.extend(edits.original.lines);
                    known.edits.original.context.extend(edits.original.context);
                } else {
                    by_buffer.insert(file.buffer, sources.len());
                    file.include(&edits.path);
                    sources.push(Source { file, opened, edits });
                }
            }
            Err(CmdError::Cancelled) => refused.extend(refusing(&edits.rows, CANCELLED)),
            Err(err) => refused.extend(refusing(&edits.rows, &err.to_string())),
        }
    }
    sources
}

fn saves(ed: &Editor, list: BufferId) -> bool {
    opt(ed, AUTO_SAVE, list, ed.view_showing(list).unwrap_or_default())
}

#[derive(Default)]
struct Grouping {
    files: Vec<FileEdits>,
    by_path: HashMap<PathBuf, usize>,
    by_name: HashMap<PathBuf, usize>,
}

impl Grouping {
    fn add(&mut self, ed: &Editor, list: BufferId, edits: &[FieldEdit], refused: &mut Refused) {
        let Some(buffer) = ed.buffers.get(list) else {
            let why: Arc<str> = Arc::from("The grep buffer was killed");
            refused.extend(edits.iter().map(|e| (e.field, Arc::clone(&why))));
            return;
        };
        for e in edits {
            let location = e
                .item
                .and_then(|key| buffer.items.get(key))
                .and_then(row_location);
            let (Some(item), Some((path, line))) = (e.item, location) else {
                refused.push((e.field, Arc::from("The row no longer names a file and a line")));
                continue;
            };
            let at = match self.by_name.get(path) {
                Some(&at) => at,
                None => {
                    let file = resolve_path(&buffer.dir, path);
                    let Some(searched) =
                        crate::buffer::output(ed, list).and_then(|out| out.sources.get(&file))
                    else {
                        refused.push((
                            e.field,
                            Arc::from(format!(
                                "{} no longer exists or could not be verified during the search",
                                path.display()
                            )),
                        ));
                        continue;
                    };
                    let files = &mut self.files;
                    let at = *self.by_path.entry(file.clone()).or_insert_with(|| {
                        files.push(FileEdits {
                            path: file,
                            searched: searched.clone(),
                            shown: Arc::from(path.display().to_string()),
                            rows: Vec::new(),
                            original: OriginalRows::default(),
                        });
                        files.len() - 1
                    });
                    self.by_name.insert(path.to_path_buf(), at);
                    at
                }
            };
            if let Some(file) = self.files.get_mut(at) {
                file.rows.push(RowEdit {
                    field: e.field,
                    item,
                    line,
                    same_line: None,
                    old: Arc::clone(&e.old),
                    new: Arc::clone(&e.new),
                });
            }
        }
    }

    /// Take one slice of the locked list and report whether more rows remain.
    fn originals(&mut self, buffer: &Buffer, from: usize) -> bool {
        let Some((text, fields)) = editable::original_fields(buffer) else {
            return false;
        };
        if from == 0 {
            for file in &mut self.files {
                file.original.text = text.clone();
            }
        }
        let context = export::context(buffer);
        let more = fields.len().max(context.len()) > from + PLAN_SLICE;
        for row in context.iter().skip(from).take(PLAN_SLICE) {
            if let Some(&i) = self.by_name.get(&row.path) {
                self.files[i]
                    .original
                    .context
                    .push((row.line, Arc::clone(&row.text)));
            }
        }
        for field in fields.skip(from).take(PLAN_SLICE) {
            let item = field.item.and_then(|k| buffer.items.get(k));
            let Some((path, line)) = item.and_then(row_location) else {
                continue;
            };
            if let Some(&i) = self.by_name.get(path) {
                self.files[i].original.lines.push((line, field.range));
            }
        }
        more
    }
}

/// Group edits in slices to keep large commits from blocking the core.
async fn plan(
    core: &AsyncCx,
    list: BufferId,
    edits: &[FieldEdit],
    refused: &mut Refused,
) -> Result<Vec<FileEdits>, Reentrant> {
    let mut grouping = Grouping::default();
    for (i, slice) in edits.chunks(PLAN_SLICE).enumerate() {
        if i > 0 {
            tokio::task::yield_now().await;
        }
        core.update(|cx| {
            let ed = cx.editor();
            ed.flush(list);
            grouping.add(ed, list, slice, refused);
        })?;
    }
    let mut from = 0;
    while !grouping.files.is_empty()
        && core.update(|cx| {
            let ed = cx.editor();
            ed.flush(list);
            ed.buffers.get(list).is_some_and(|b| grouping.originals(b, from))
        })?
    {
        from += PLAN_SLICE;
        tokio::task::yield_now().await;
    }
    Ok(grouping.files)
}

/// Only a new buffer that survived the visit belongs to the commit.
async fn open(
    core: &AsyncCx,
    edits: &FileEdits,
    cancel: &CancelToken,
) -> Result<(EditedFile, bool), CmdError> {
    let original = &edits.path;
    let shown = &edits.shown;
    let changed = || CmdError::user(format!("{shown} changed since the search"));
    cancel.check()?;
    // Keep the reported spelling as an alias for the later save checks.
    let path = &crate::nav::checked_path(core, original, shown, cancel).await?;
    // Check before visiting so a deleted file cannot be recreated by auto-save.
    cancellable(cancel, check(core, path, shown)).await??;
    if !cancellable(cancel, core.services().vfs.stat(path))
        .await?
        .is_ok_and(|now| now.is_unchanged(&edits.searched))
    {
        return Err(changed());
    }
    cancel.check()?;
    visit::recheck_alias(core, path, cancel).await?;
    let (source, created) = core.update(|cx| visit::visit(cx, path))?;
    let (b, opened) = if created {
        match visit::load_merging(core, source, cancel).await {
            Ok(Loaded::File) => (source, true),
            Ok(Loaded::Merged(other)) => (other, false),
            other => {
                core.update(|cx| visit::close_unused(cx.editor(), source))?;
                return Err(match other {
                    Ok(Loaded::NewFile) => CmdError::user(format!("{shown} no longer exists")),
                    Ok(_) => CmdError::user(format!("{shown} does not read as text")),
                    Err(err) => err,
                });
            }
        }
    } else {
        (source, false)
    };
    let result = core.read(|r| {
        let buffer = r.editor().buffers.get(b).ok_or(CmdError::Cancelled)?;
        if buffer.flags.contains(BufferFlags::LOADING) {
            return Err(CmdError::user(format!("{shown} is still being read")));
        }
        if !buffer
            .file
            .as_ref()
            .and_then(|f| f.stat.as_ref())
            .is_some_and(|s| s.is_unchanged(&edits.searched))
        {
            return Err(changed());
        }
        Ok((EditedFile::of(buffer).ok_or(CmdError::Cancelled)?, opened))
    })?;
    if result.is_err() && opened {
        core.update(|cx| visit::close_unused(cx.editor(), b))?;
    }
    result
}

async fn check(core: &AsyncCx, path: &Path, shown: &str) -> Result<(), CmdError> {
    let vfs = Arc::clone(&core.services().vfs);
    // Unix checks the current user's access, which mode bits alone cannot tell us.
    // On Windows this checks only the read-only attribute. ACLs can still deny the save.
    match vfs.writable(path).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(CmdError::user(format!("{shown} is not writable"))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            Err(CmdError::user(format!("{shown} no longer exists")))
        }
        Err(err) => Err(CmdError::user(format!("Cannot read {shown}: {err}"))),
    }
}

/// Plans one change on the CPU pool. Only the visit and version we opened can take it.
async fn apply(
    core: &AsyncCx,
    list: BufferId,
    file: &mut EditedFile,
    edits: FileEdits,
    cancel: &CancelToken,
) -> (Vec<usize>, Refused) {
    let FileEdits {
        shown,
        mut rows,
        original,
        ..
    } = edits;
    if cancel.is_cancelled() {
        return (Vec::new(), refusing(&rows, CANCELLED).collect());
    }
    let source = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(list);
        ed.flush(file.buffer);
        let source = ed.buffers.get(file.buffer).filter(|b| file.current(b))?;
        let buffer = ed.buffers.get(list)?;
        let lines = buffer.ext.get::<LineTargets>();
        for row in &mut rows {
            row.same_line = lines.and_then(|hits| hits.stayed(source, row.item, row.line));
        }
        Some((source.text().clone(), export::original_rows(buffer)))
    });
    let rows: Arc<[RowEdit]> = Arc::from(rows);
    let refuse = |why: &str| (Vec::new(), refusing(&rows, why).collect());
    let (text, narrowed) = match source {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return refuse(&format!("{shown} changed during the commit")),
        Err(err) => return refuse(&err.to_string()),
    };
    let base = file.version;
    let (job_rows, job_shown) = (Arc::clone(&rows), Arc::clone(&shown));
    let job = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |cancel| {
            let ambiguous = original.ambiguous(narrowed.as_deref(), &text, &job_rows, cancel);
            let plan = Plan::of(&text, &job_rows, &job_shown, &ambiguous);
            let change = plan.change(&text, base, &job_rows);
            (plan, change)
        });
    let Ok((plan, change)) = job.await else {
        return refuse(CANCELLED);
    };
    if let Err(err) = file.check_names(core, cancel).await {
        return refuse(&err.to_string());
    }
    core.update(|cx| {
        let (mut applied, refused) = apply_plan(cx, file, &shown, &rows, plan, change, cancel);
        if !applied.is_empty() {
            rebase(cx.editor(), list, file.buffer, applied.iter().map(|&i| &rows[i]));
            for i in &mut applied {
                *i = rows[*i].field;
            }
        }
        (applied, refused)
    })
    .unwrap_or_else(|err| refuse(&err.to_string()))
}

/// Only a successful write establishes a new source row. Unedited items keep
/// their own anchors even when a split changes the numbers printed beside them.
fn rebase<'a>(ed: &mut Editor, list: BufferId, source: BufferId, rows: impl Iterator<Item = &'a RowEdit>) {
    ed.flush(list);
    ed.flush(source);
    let Some([buffer, source]) = ed.buffers.pair_mut(list, source) else {
        return;
    };
    let Some(hits) = buffer.ext.get_mut::<LineTargets>() else {
        return;
    };
    let mut shift = 0;
    for row in rows {
        let line = row.line + shift;
        shift += row.new.matches('\n').count() as u32;
        let Some(Target::Location { at, end, .. }) =
            buffer.items.get_mut(row.item).and_then(|i| i.target.as_mut())
        else {
            continue;
        };
        let (changed, inserted) = ned_core::files::diff::changed_text(&row.old, &row.new);
        let first = row.new.find('\n').unwrap_or(row.new.len());
        let column = |pos: &mut LocPos, start: bool| {
            let LocPos::LineCol { col, unit, .. } = pos else {
                return 0;
            };
            let old = export::byte_of(&row.old, *col, *unit);
            // Follow a prefix insertion, but enclose a replacement of the match.
            let new = if old < changed.start || (!start && old == changed.start) {
                old
            } else if old >= changed.end {
                changed.start + inserted.len() + (old - changed.end)
            } else if start {
                changed.start
            } else {
                changed.start + inserted.len()
            };
            *unit = ColumnUnit::Byte;
            *col = new.min(first) as u32;
            *col as usize
        };
        hits.written(
            source,
            row.item,
            line,
            column(at, true),
            end.as_mut().map(|p| column(p, false)),
        );
    }
}

#[derive(Debug)]
struct Plan {
    accepted: Vec<(Range<Pos>, usize)>,
    refused: Refused,
}

impl Plan {
    /// When rows compete for one line, the first matching row in display order wins.
    fn of(text: &Text, rows: &[RowEdit], shown: &str, ambiguous: &HashSet<&str>) -> Plan {
        let mut order: Vec<usize> = (0..rows.len()).collect();
        // Aliases of one file can bring their rows together out of display order.
        order.sort_unstable_by_key(|&i| (rows[i].line, rows[i].field));
        let mut accepted: Vec<(Range<Pos>, usize)> = Vec::new();
        let mut refused = Vec::new();
        for i in order {
            let row = &rows[i];
            let taken = accepted
                .last()
                .is_some_and(|&(_, last)| rows[last].line == row.line);
            match current(text, row, ambiguous) {
                Ok(_) if taken => refused.push((
                    row.field,
                    Arc::from(format!("{shown}:{}: another row changes this line", row.line)),
                )),
                Ok(range) => accepted.push((range, i)),
                Err(why) => refused.push((row.field, Arc::from(format!("{shown}:{}: {why}", row.line)))),
            }
        }
        Plan { accepted, refused }
    }

    fn change(&self, text: &Text, base: Version, rows: &[RowEdit]) -> PreparedChange {
        let mut edits = ChangeSet::builder(text.len());
        for (range, i) in &self.accepted {
            // Preserve match anchors in the unchanged part of a row.
            let row = &rows[*i];
            let (changed, replacement) = ned_core::files::diff::changed_text(&row.old, &row.new);
            edits.replace(
                range.start + changed.start..range.start + changed.end,
                replacement,
            );
        }
        PreparedChange::from_edits(text, base, edits.build())
    }
}

/// A ready plan can win the race with an interrupt. Check again in the update that edits the buffer.
fn apply_plan(
    cx: &mut Cx<'_>,
    file: &mut EditedFile,
    shown: &str,
    rows: &[RowEdit],
    plan: Plan,
    change: PreparedChange,
    cancel: &CancelToken,
) -> (Vec<usize>, Refused) {
    if cancel.is_cancelled() {
        return (Vec::new(), refusing(rows, CANCELLED).collect());
    }
    let b = file.buffer;
    let ed = cx.editor();
    ed.flush(b);
    let Some(buffer) = ed.buffers.get(b).filter(|b| file.current(b)) else {
        let why = format!("{shown} changed during the commit");
        return (Vec::new(), refusing(rows, &why).collect());
    };
    if buffer
        .flags
        .intersects(BufferFlags::READ_ONLY | BufferFlags::LOADING)
    {
        let why = format!("Buffer {} is read-only", buffer.name());
        return (Vec::new(), refusing(rows, &why).collect());
    }
    let guarded = buffer.spans().has_guards();
    let Plan {
        accepted,
        mut refused,
    } = plan;
    let refuse_accepted = |mut refused: Refused, reason: String| {
        let why: Arc<str> = Arc::from(reason);
        refused.extend(accepted.iter().map(|&(_, i)| (rows[i].field, Arc::clone(&why))));
        (Vec::new(), refused)
    };
    let mut tx = match cx.edit(b) {
        Ok(tx) => tx,
        Err(err) => return refuse_accepted(refused, format!("{shown}: {err}")),
    };
    let mut applied = Vec::with_capacity(accepted.len());
    if guarded {
        // From the last line up, so each range still holds its line.
        for (range, i) in accepted.into_iter().rev() {
            let row = &rows[i];
            match tx.replace(range, &row.new) {
                Ok(()) => applied.push(i),
                Err(err) => refused.push((row.field, Arc::from(format!("{shown}:{}: {err}", row.line)))),
            }
        }
        applied.reverse();
    } else {
        if let Err(err) = tx.apply_prepared(change) {
            let why = match err {
                ned_core::edit::EditError::Stale => format!("{shown} has an edit in progress"),
                _ => format!("{shown}: {err}"),
            };
            return refuse_accepted(refused, why);
        }
        applied.extend(accepted.into_iter().map(|(_, i)| i));
    }
    // The change is one undo group of its own, and the buffer is modified before the save looks at it.
    if let Some(version) = commit_buffer(cx, b) {
        file.version = version;
    }
    (applied, refused)
}

fn current(text: &Text, row: &RowEdit, ambiguous: &HashSet<&str>) -> Result<Range<Pos>, &'static str> {
    if row.line > text.line_count() {
        return Err("the file has no such line any more");
    }
    let range = text.line_range(row.line - 1);
    let holds = text
        .get_slice(range.clone())
        .is_some_and(|s| s.to_cow() == *row.old);
    let same_line = row.same_line.unwrap_or_else(|| !ambiguous.contains(&*row.old));
    if holds && same_line {
        Ok(range)
    } else {
        Err("the line changed since the search")
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

#[cfg(test)]
mod tests {
    use ned_core::buffer::BufferSpec;
    use ned_core::files::FileBinding;

    use super::*;

    fn edit(field: usize, line: u32, old: &str, new: &str) -> RowEdit {
        RowEdit {
            field,
            item: ItemKey::default(),
            line,
            same_line: None,
            old: Arc::from(old),
            new: Arc::from(new),
        }
    }

    #[test]
    fn rows_apply_only_to_lines_that_still_hold_their_text() {
        let text = Text::from("alpha\nbeta\r\ngamma\n");
        assert_eq!(
            current(&text, &edit(0, 2, "beta", "new"), &HashSet::new()),
            Ok(6..10),
            "the line without its CR LF"
        );
        assert_eq!(
            current(&text, &edit(0, 1, "ALPHA", "new"), &HashSet::new()),
            Err("the line changed since the search")
        );
        assert_eq!(
            current(&text, &edit(0, 4, "", "new"), &HashSet::new()),
            Err("the file has no such line any more")
        );
    }

    #[test]
    fn removing_a_duplicate_then_its_preceding_newline_loses_only_that_target() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.update(|cx| {
            let text = Text::from("alpha\ntag\ntag\n");
            let b = cx
                .editor()
                .create_buffer(BufferSpec::scratch("tags").with_text(text.clone()));
            let version = cx.editor().buffers.get(b).unwrap().version();
            for range in [10..13, 9..10] {
                cx.edit(b).unwrap().delete(range).unwrap();
                commit_buffer(cx, b).unwrap();
            }
            let source = cx.editor().buffers.get(b).unwrap();
            assert_eq!(mapped_line(source, version, &text, 2), Some(2));
            assert_eq!(mapped_line(source, version, &text, 3), None);
        });
    }

    #[test]
    fn a_retargeted_alias_cannot_shift_rows_of_its_new_file() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.update(|cx| {
            let ed = cx.editor();
            let text = Text::from("x\ntag\ntag\n");
            let source = ed.create_buffer(BufferSpec::scratch("a").with_text(text.clone()));
            let b = ed.buffers.get_mut(source).unwrap();
            b.file = Some(FileBinding {
                path: "/a".into(),
                canonical: Some("/a".into()),
                ..FileBinding::default()
            });
            let mut file = EditedFile::of(b).unwrap();
            file.include(Path::new("/link"));
            let after = HashMap::from([(source, (file.version, text))]);
            let list = ed.create_buffer(
                BufferSpec::scratch("rows").with_text(Text::from("link:1:x\nb:2:tag\na:2:tag\n")),
            );
            let items = &mut ed.buffers.get_mut(list).unwrap().items;
            let target = |path: &str, line| {
                Item::new(ned_core::list::ItemKind::Match).with_target(Target::Location {
                    file: FileRef::Path(path.into()),
                    at: LocPos::LineCol {
                        line,
                        col: 0,
                        unit: ned_base::ColumnUnit::Byte,
                    },
                    end: None,
                })
            };
            let link = items.push(0..7, target("/link", 1));
            let other = items.push(9..13, target("/b", 2));
            let original = items.push(17..21, target("/a", 2));
            let edit = FieldEdit {
                field: 0,
                item: Some(link),
                old: "alpha".into(),
                new: "x".into(),
            };
            let files = HashMap::from([
                ("/link".into(), Identity::Canonical("/b".into())),
                ("/b".into(), Identity::Canonical("/b".into())),
                ("/a".into(), Identity::Canonical("/a".into())),
            ]);
            cx.edit(source).unwrap().insert(0, "header\n").unwrap();
            commit_buffer(cx, source).unwrap();
            plan_numbers(cx.editor(), list, &[edit], &[(file, vec![0])], &after, &files);
            let buffer = cx.editor().buffers.get(list).unwrap();
            assert!(buffer.ext.get::<NewNumbers>().unwrap().sources.contains(&source));
            renumber(cx, list);
            let items = &cx.editor().buffers.get(list).unwrap().items;
            assert!(items.get(link).unwrap().target.is_none());
            assert_eq!(row_location(items.get(other).unwrap()).unwrap().1, 2);
            assert_eq!(row_location(items.get(original).unwrap()).unwrap().1, 3);
        });
    }

    #[test]
    fn a_completed_plan_cannot_run_after_an_interrupt_or_over_an_open_transaction() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
            let b = ed.views[view].buffer;
            ed.buffers.get_mut(b).unwrap().file = Some(FileBinding {
                path: "/x".into(),
                ..FileBinding::default()
            });
            cx.edit(b).unwrap().insert(0, "one\n").unwrap();
            commit_buffer(cx, b);
            for interrupt in [true, false] {
                let cancel = CancelToken::detached();
                let buffer = cx.editor().buffers.get(b).unwrap();
                let mut file = EditedFile::of(buffer).unwrap();
                let rows = [edit(0, 1, "one", "changed")];
                let plan = Plan::of(buffer.text(), &rows, "x", &HashSet::new());
                let change = plan.change(buffer.text(), file.version, &rows);
                let reason = if interrupt {
                    cancel.cancel();
                    CANCELLED
                } else {
                    cx.edit(b).unwrap().insert(0, "X").unwrap();
                    "edit in progress"
                };
                let (applied, refused) = apply_plan(cx, &mut file, "x", &rows, plan, change, &cancel);
                assert!(applied.is_empty());
                assert!(refused[0].1.contains(reason));
                let expected = if interrupt { "one\n" } else { "Xone\n" };
                assert_eq!(
                    cx.editor().buffers.get(b).unwrap().text().rope().to_string(),
                    expected
                );
            }
        });
    }

    #[test]
    fn a_plan_applies_rows_in_line_order_and_the_first_row_of_a_line_wins() {
        let text = Text::from("alpha\nbeta\r\ngamma\n");
        let rows = [
            edit(0, 3, "gamma", "GAMMA"),
            edit(1, 1, "alpha", "Alpha\nmore"),
            edit(2, 3, "gamma", "other"),
            edit(3, 2, "BETA", "x"),
        ];
        let plan = Plan::of(&text, &rows, "a.rs", &HashSet::new());
        assert_eq!(plan.accepted, vec![(0..5, 1), (12..17, 0)]);
        let reasons: Vec<(usize, &str)> = plan.refused.iter().map(|(f, why)| (*f, &**why)).collect();
        assert_eq!(
            reasons,
            vec![
                (3, "a.rs:2: the line changed since the search"),
                (2, "a.rs:3: another row changes this line"),
            ]
        );
        let change = plan.change(&text, Version::ZERO, &rows);
        assert_eq!(
            change.result.slice(0..change.result.len()).to_cow(),
            "Alpha\nmore\nbeta\r\nGAMMA\n",
            "a line break in a row's new text moves no other row, and CR LF stays"
        );
    }
}
