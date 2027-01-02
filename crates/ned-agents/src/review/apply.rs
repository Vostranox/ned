// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Apply checkpoint review decisions to buffers and the worktree. Save only previously clean buffers.
//! Use the reviewed diff in both directions so Git can detect conflicts.

use std::ffi::OsString;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use ned_base::{BufferId, CancelToken, Prio, Version};
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::files::attribution::{self, Claimant};
use ned_core::files::encoding::{FileForm, as_written};
use ned_core::files::{save, sync, visit};
use ned_core::list::{CommitReport, FieldEdit};
use ned_core::proposal::ReviewSave;
use ned_core::{AsyncCx, CmdError, CmdResult, Editor};
use ned_git::blobs::{BlobCache, Entry, matches_blob};
use ned_git::cli::{Input, Invocation};
use ned_git::eol::{Clean, EolRule, LineEnds, Route};
use ned_git::gutter::{Base, Lines};
use ned_git::ops::{ApplyTarget, Conflicts};
use ned_git::parse::diff::{DiffSet, FileDiff, FileStatus};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::patch::PatchPath;
use ned_git::{ApplyArgs, GitError, PatchBuilder, RepoHandle, WriteOp};
use ned_git_ui::sections::HunkPart;
use ned_platform::fs::{Bytes, FileKind, Stat, Vfs};
use ned_text::{Assoc, ChangeLog, ChangeSet, Edit, PreparedChange, Text};
use rustc_hash::FxHashMap;

use super::buffer::{self, Subject};
use super::checkpoint::git_error;
use super::model::{self, Side, SideLine, Unit};
use super::{proposal, udiff};

pub(crate) struct Done {
    pub units: Vec<Unit>,
    pub result: CmdResult,
}

/// A save hook may advance the text version. A new file form always belongs to the user.
#[derive(Clone, Copy)]
pub(super) struct Revision {
    pub version: Version,
    pub form: FileForm,
}

impl Revision {
    pub(super) async fn save(
        &mut self,
        core: &AsyncCx,
        b: BufferId,
        path: &Path,
        requested: &Path,
        existed: bool,
        verbatim: Option<&save::DiskVersion>,
    ) -> Result<Option<usize>, CmdError> {
        let mut guard = save::SaveGuard {
            path,
            version: self.version,
            form: Some(self.form),
            existed: Some(existed),
        };
        let saving = Rc::new(());
        core.update(|cx| {
            if let Some(buffer) = cx.editor().buffers.get_mut(b) {
                buffer.ext.insert(ReviewSave(Rc::downgrade(&saving)));
            }
        })?;
        let result = Box::pin(save::save_guarded_for(
            core,
            b,
            &CancelToken::detached(),
            &mut guard,
            requested,
            verbatim,
        ))
        .await;
        self.version = guard.version;
        Ok(result?.map(|receipt| receipt.bytes))
    }
}

/// The edit is already in the buffer. Repeating its decision retries only the save.
#[derive(Clone)]
pub(super) struct PendingSave {
    buffer: BufferId,
    at: Revision,
    from: Side,
    units: Vec<Unit>,
}

/// One hunk as it landed in the buffer. Its base line number may name another copy of the same text.
#[derive(Clone)]
pub(super) struct Restored {
    buffer: BufferId,
    version: Version,
    inverse: Edit,
    expected: Arc<str>,
}

impl Restored {
    pub(super) fn unsaved(&self, ed: &mut Editor) -> bool {
        ed.flush(self.buffer);
        ed.buffers.get(self.buffer).is_some_and(|b| {
            b.unsaved_file()
                && b.saved_version().is_none_or(|saved| saved < self.version)
                && (b.version() == self.version || self.undo(b.changes(), b.text()).is_some())
        })
    }

    fn after_hooks(&mut self, log: &ChangeLog, text: &Text, version: Version) {
        let at = self.inverse.at.clone();
        let Some(at) = model::mapped(log, self.version, at, !self.expected.ends_with('\n')) else {
            return;
        };
        if let Some(actual) = text.get_slice(at.clone()) {
            self.expected = Arc::from(actual.to_cow().as_ref());
            self.inverse.at = at;
            self.version = version;
        }
    }

    /// Follow subsequent edits outside the hunk. Never search for a substitute if its text changed.
    fn undo(&self, log: &ChangeLog, text: &Text) -> Option<Edit> {
        let at = &self.inverse.at;
        let range = if at.is_empty() {
            let gap = log.map_gap(self.version, at.start)?;
            gap..gap
        } else {
            log.map(self.version, at.start, Assoc::After)?..log.map(self.version, at.end, Assoc::Before)?
        };
        if range.start > range.end
            || range.end > text.len()
            || !model::at_line_start(text, range.start)
            || (range.end != text.len() && !model::at_line_start(text, range.end))
            || !model::same_bytes(text, range.clone(), self.expected.as_bytes())
        {
            return None;
        }
        Some(Edit {
            at: range,
            text: Arc::clone(&self.inverse.text),
        })
    }
}

/// A refresh can renumber files and hunks while a reversal is waiting for a save.
pub(super) fn remap_saves(review: &mut buffer::ReviewState, keyed: &model::Keyed) {
    if review.unsaved.is_empty() {
        return;
    }
    let units: FxHashMap<_, _> = keyed
        .units()
        .iter()
        .filter_map(|&u| Some((keyed.key(u)?, u)))
        .collect();
    review.unsaved.retain(|_, pending| {
        pending.units.iter_mut().all(|unit| {
            let Some(key) = review.keyed.key(*unit) else {
                return false;
            };
            let Some(&new) = units.get(&key) else { return false };
            if pending.from == Side::New && !review.restored.contains_key(&key) {
                return false;
            }
            *unit = new;
            true
        })
    });
}

struct Ctx {
    repo: RepoHandle,
    diff: Arc<DiffSet>,
    snapshot: buffer::Snapshot,
}

impl Ctx {
    fn source(&self, from: Side) -> &Arc<str> {
        match from {
            Side::New => &self.snapshot.tree,
            Side::Old => &self.snapshot.commit,
        }
    }
}

/// The checkpoint sees saved lines. Map from that version even if typing began before the review.
pub(super) fn saved_text(ed: &Editor, b: BufferId) -> Option<(Version, Text)> {
    let buffer = ed.buffers.get(b)?;
    let version = if buffer.modified() {
        buffer.saved_version()?
    } else {
        // Undo can restore the saved history node at a much newer version.
        buffer.version()
    };
    Some((version, sync::state(ed, b)?.base().clone()))
}

fn ctx(core: &AsyncCx, buf: BufferId) -> Result<Ctx, CmdError> {
    core.read(|r| {
        let review = buffer::state(r.editor(), buf)?;
        match &review.subject {
            Subject::Checkpoint(c) => Some(Ctx {
                repo: c.repo.clone(),
                diff: Arc::clone(&review.keyed.diff),
                snapshot: c.snapshot.clone(),
            }),
            Subject::Proposal(_) => None,
        }
    })?
    .ok_or_else(buffer::not_a_review)
}

/// `Side::New` rejects units and `Side::Old` reapplies them.
/// A failure leaves successful changes in place.
pub(crate) async fn put(core: &AsyncCx, buf: BufferId, units: &[Unit], from: Side) -> Done {
    let ctx = match ctx(core, buf) {
        Ok(ctx) => ctx,
        Err(err) => {
            return Done {
                units: Vec::new(),
                result: Err(err),
            };
        }
    };
    let mut done = Done {
        units: Vec::new(),
        result: Ok(()),
    };
    let mut by_git: Vec<(usize, Vec<usize>)> = Vec::new();
    for group in units.chunk_by(|a, b| a.file == b.file) {
        let index = group[0].file;
        let Some(file) = ctx.diff.files.get(index) else {
            continue;
        };
        if file.protected {
            done.failed(CmdError::user(format!("{} cannot be edited here", file.path)));
            continue;
        }
        let metadata = model::metadata(file).count();
        if metadata > 0 && group.len() < file.hunks.len() + metadata {
            let result = Box::pin(apply_parts(core, buf, &ctx, group, from)).await;
            done.settle(group, &[index], result);
            continue;
        }
        let hunks: Vec<_> = group.iter().filter_map(|u| u.hunk_index()).collect();
        let path = file.path.under(&ctx.repo.paths().worktree);
        // Reversing an addition removes the file. Only edits to its contents go through the buffer.
        if file.status != FileStatus::Modified || !model::in_buffer(file) || hunks.is_empty() {
            by_git.push((index, hunks));
            continue;
        }
        let result = put_open(core, buf, &ctx, index, &hunks, from).await;
        let (b, save) = match result {
            Ok(Some(applied)) => applied,
            Ok(None) => {
                by_git.push((index, hunks));
                continue;
            }
            Err(err) => {
                done.failed(err);
                continue;
            }
        };
        done.settle(group, &[index], Ok(()));
        if let Some(at) = save {
            let mut pending = PendingSave {
                buffer: b,
                at,
                from,
                units: group.to_vec(),
            };
            if let Err(err) = save_decision(core, buf, &path, &mut pending).await {
                let _ = core.update(|cx| {
                    if let Some(review) = buffer::state_mut(cx.editor(), buf) {
                        review.unsaved.insert(path, pending);
                    }
                });
                done.failed(err);
            }
        }
    }
    if !by_git.is_empty() {
        through_git(core, &ctx, &by_git, from, units, &mut done).await;
    }
    done
}

impl Done {
    fn settle(&mut self, units: &[Unit], files: &[usize], result: CmdResult) {
        match result {
            Ok(()) => self
                .units
                .extend(units.iter().copied().filter(|u| files.contains(&u.file))),
            Err(err) => self.failed(err),
        }
    }

    fn failed(&mut self, err: CmdError) {
        if self.result.is_ok() {
            self.result = Err(err);
        }
    }
}

enum Swap {
    Reject(Vec<usize>),
    Undo(Vec<(usize, Restored)>),
    Edited(Vec<(usize, Side, Vec<SideLine>)>),
}

/// None when only Git can convert the lines. A worktree patch must leave dirty buffers alone.
async fn buffer_rule(
    core: &AsyncCx,
    repo: &RepoHandle,
    path: &Path,
    b: BufferId,
    file: &FileDiff,
) -> Result<Option<EolRule>, CmdError> {
    let cache = BlobCache::shared(repo).interactive();
    let cancel = CancelToken::detached();
    let mut rule = cache
        .ask_rule(path)
        .map_err(git_error)?
        .read(&cancel)
        .await
        .map_err(git_error)?;
    let checkout = rule.route == Route::Checkout
        || rule.worktree_encoding.is_some()
            && core.update(|cx| {
                let ed = cx.editor();
                ed.flush(b);
                ed.buffers.get(b).is_none_or(|buf| !rule.reads_as(buf.meta()))
            })?;
    if checkout {
        core.update(|cx| check_clean(cx.editor(), b, path, file))??;
        return Ok(None);
    }
    if rule.line_ends == LineEnds::Auto {
        rule.index_has_crlf = cache.index_has_crlf(path, cancel).await.map_err(git_error)?;
    }
    Ok(Some(rule))
}

fn check_clean(ed: &mut Editor, b: BufferId, path: &Path, file: &FileDiff) -> CmdResult {
    ed.flush(b);
    if ed.buffers.visiting(path) != Some(b) || ed.buffers.get(b).is_none_or(|buf| buf.unsaved_file()) {
        return Err(CmdError::user(format!("{} cannot be edited here", file.path)));
    }
    Ok(())
}

async fn put_open(
    core: &AsyncCx,
    buf: BufferId,
    ctx: &Ctx,
    index: usize,
    hunks: &[usize],
    from: Side,
) -> Result<Option<(BufferId, Option<Revision>)>, CmdError> {
    let file = &ctx.diff.files[index];
    let path = file.path.under(&ctx.repo.paths().worktree);
    let (open, undo) = core.read(|r| {
        let ed = r.editor();
        let mut undo = Vec::new();
        if from == Side::Old
            && let Some(review) = buffer::state(ed, buf)
        {
            for &h in hunks {
                let unit = Unit::hunk(index, h);
                if let Some(key) = review.keyed.key(unit)
                    && let Some(saved) = review.restored.get(&key)
                {
                    undo.push((h, saved.clone()));
                }
            }
        }
        (ed.buffers.visiting(&path), undo)
    })?;
    // A whole-file undo can include rejections made before the visit. Validate
    // and apply the group together, never half in the buffer and half on disk.
    if let Some(b) = open
        && ((from == Side::Old && undo.len() != hunks.len())
            || hunks.iter().any(|&i| model::needs_checkout(file, i)))
    {
        core.update(|cx| check_clean(cx.editor(), b, &path, file))??;
        return Ok(None);
    }
    if undo.iter().any(|(_, r)| Some(r.buffer) != open) {
        return Err(CmdError::user("The file's buffer is gone"));
    }
    let Some(b) = open else { return Ok(None) };
    let (swap, rule) = if from == Side::Old {
        (Swap::Undo(undo), EolRule::none())
    } else {
        let Some(rule) = buffer_rule(core, &ctx.repo, &path, b, file).await? else {
            return Ok(None);
        };
        (Swap::Reject(hunks.to_vec()), rule)
    };
    let Some(Applied { save, restored }) = in_buffer(core, ctx, b, &path, file, swap, rule).await? else {
        core.update(|cx| check_clean(cx.editor(), b, &path, file))??;
        return Ok(None);
    };
    if !restored.is_empty() {
        core.update(|cx| {
            if let Some(review) = buffer::state_mut(cx.editor(), buf) {
                for (h, saved) in restored {
                    let unit = Unit::hunk(index, h);
                    if let Some(key) = review.keyed.key(unit) {
                        review.restored.insert(key, saved);
                    }
                }
            }
        })?;
    }
    Ok(Some((b, save)))
}

pub(super) async fn retry_save(
    core: &AsyncCx,
    buf: BufferId,
    generation: u64,
    units: &[Unit],
    from: Side,
) -> Result<bool, CmdError> {
    let pending = core.read(|r| {
        let review = buffer::state(r.editor(), buf)?;
        let Subject::Checkpoint(c) = &review.subject else {
            return None;
        };
        let file = review.keyed.diff.files.get(units.first()?.file)?;
        let path = file.path.under(&c.repo.paths().worktree);
        let pending = review.unsaved.get(&path)?;
        (pending.from == from && units == pending.units).then(|| (path, pending.clone()))
    })?;
    let Some((path, mut pending)) = pending else {
        return Ok(false);
    };
    let _turn = core.update(|cx| buffer::occupy(cx.editor(), buf, generation))??;
    let _links = buffer::reserve_links(core, buf, &pending.units).await?;
    let saved = save_decision(core, buf, &path, &mut pending).await;
    core.update(|cx| {
        if let Some(review) = buffer::state_mut(cx.editor(), buf) {
            if saved.is_ok() {
                review.unsaved.remove(&path);
            } else {
                review.unsaved.insert(path, pending);
            }
        }
    })?;
    saved.map(|_| true)
}

/// Include the save hooks in the rejection, even when the write needs a retry.
async fn save_decision(core: &AsyncCx, buf: BufferId, path: &Path, pending: &mut PendingSave) -> CmdResult {
    let before = pending.at.version;
    let result = save_applied(core, pending.buffer, &mut pending.at, path).await;
    if pending.from == Side::New && pending.at.version != before {
        core.update(|cx| {
            let ed = cx.editor();
            ed.flush(pending.buffer);
            let Some(b) = ed
                .buffers
                .get(pending.buffer)
                .filter(|b| b.version() == pending.at.version)
            else {
                return;
            };
            let (text, log) = (b.text().clone(), b.changes().clone());
            if let Some(review) = buffer::state_mut(ed, buf) {
                for &unit in &pending.units {
                    if let Some(key) = review.keyed.key(unit)
                        && let Some(saved) = review.restored.get_mut(&key)
                        && saved.buffer == pending.buffer
                        && saved.version == before
                    {
                        saved.after_hooks(&log, &text, pending.at.version);
                    }
                }
            }
        })?;
    }
    result.map(drop)
}

/// Keep the post-hook version for a retry. A skipped save leaves the edit in the buffer.
async fn save_applied(core: &AsyncCx, b: BufferId, at: &mut Revision, path: &Path) -> Result<bool, CmdError> {
    if at.save(core, b, path, path, true, None).await?.is_none() {
        core.update(|cx| cx.editor().message_literal(skipped(path)))?;
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn skipped(path: &std::path::Path) -> String {
    format!(
        "{} was not saved because its buffer changed or closed",
        path.display()
    )
}

struct Applied {
    save: Option<Revision>,
    restored: Vec<(usize, Restored)>,
}

async fn in_buffer(
    core: &AsyncCx,
    ctx: &Ctx,
    b: BufferId,
    target: &Path,
    file: &FileDiff,
    swap: Swap,
    rule: EolRule,
) -> Result<Option<Applied>, CmdError> {
    let blob = if matches!(swap, Swap::Undo(_)) {
        None
    } else {
        Some(reviewed_blob(ctx, file).await?)
    };
    let (text, version, unsaved, name, form, log, reviewed) = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let buffer = ed.buffers.get(b)?;
            let reviewed = ctx
                .snapshot
                .visits
                .get(&b)
                .cloned()
                .or_else(|| saved_text(ed, b))?;
            Some((
                buffer.text().clone(),
                buffer.version(),
                buffer.unsaved_file(),
                buffer.name().to_string(),
                buffer.form(),
                buffer.changes().clone(),
                reviewed,
            ))
        })?
        .ok_or_else(|| CmdError::user("The file's buffer is gone"))?;
    let file = file.clone();
    let path = file.path.to_string();
    let prepared = core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            let meta = form.meta;
            let clean = Clean::of(&rule, &text, &meta);
            // Git sees CR-only text as one line. A CRLF save can also leave LF
            // in the buffer. Only use the checked disk patch for a clean visit.
            let eol = form.written_meta().eol;
            if !unsaved
                && matches!(swap, Swap::Reject(_))
                && clean == Clean::AsIs
                && (eol == ned_text::Eol::Cr
                    || (text.len() < reviewed.1.len()
                        && as_written(&text, eol).is_some_and(|physical| physical == reviewed.1)))
            {
                return Ok(None);
            }
            let placement = blob.map(|bytes| {
                let (saved_at, saved) = &reviewed;
                let disk = if model::same_bytes(saved, 0..saved.len(), &bytes) {
                    Vec::new()
                } else {
                    Base::new(bytes).diff_as(saved, Clean::of(&rule, saved, &meta))
                };
                model::Placement {
                    saved,
                    disk,
                    edits: (version != *saved_at && text != *saved).then_some((*saved_at, &log)),
                }
            });
            let reversing = !matches!(swap, Swap::Edited(_));
            let (changes, order) = changes_for(&text, &file, swap, &log, clean, meta.eol, placement)?;
            // A byte-preserving Git hunk can restore one LF in an otherwise CRLF file.
            // The visit's writer would silently turn it back into CRLF.
            if reversing
                && clean == Clean::AsIs
                && eol != ned_text::Eol::Lf
                && changes
                    .edits()
                    .iter()
                    .any(|edit| as_written(&Text::from(edit.text.as_ref()), eol).is_some())
            {
                return Ok(None);
            }
            let prepared = PreparedChange::from_edits(&text, version, changes);
            let restored = order
                .into_iter()
                .enumerate()
                .map(|(i, h)| {
                    (
                        h,
                        Restored {
                            buffer: b,
                            version: version.next(),
                            inverse: prepared.inverse.edits()[i].clone(),
                            expected: Arc::clone(&prepared.changes.edits()[i].text),
                        },
                    )
                })
                .collect();
            Ok::<_, usize>(Some((prepared, restored)))
        })
        .await?
        .map_err(|hunk| CmdError::user(format!("Hunk {} of {path} is no longer in {name}", hunk + 1)))?;
    let Some((prepared, restored)) = prepared else {
        return Ok(None);
    };
    // A deleted file keeps its visiting buffer and last known stat.
    if proposal::file_version(core, target).await?.is_none() {
        return Err(CmdError::user(format!(
            "{} changed on disk during the review",
            target.display()
        )));
    }
    let (at, unsaved) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        if ed.buffers.visiting(target) != Some(b) {
            return Err(CmdError::user("The file's buffer is gone"));
        }
        // An encoding choice during the wait leaves the text version unchanged.
        let buffer = ed
            .buffers
            .get(b)
            .ok_or_else(|| CmdError::user("The file's buffer is gone"))?;
        let unsaved = unsaved || buffer.unsaved_file();
        let form = buffer.form();
        let mut tx = cx
            .edit_with(b, Origin::User, Caps::empty())
            .map_err(|err| CmdError::user(err.to_string()))?;
        tx.apply_prepared(prepared)
            .map_err(|err| err.on_stale(|| CmdError::user("The buffer changed meanwhile: try again")))?;
        // Give the change its own undo step and mark the buffer modified before saving.
        let version =
            commit_buffer(cx, b).ok_or_else(|| CmdError::user("The buffer changed meanwhile: try again"))?;
        Ok((Revision { version, form }, unsaved))
    })??;
    if unsaved {
        core.update(|cx| {
            cx.editor().message(format!(
                "{name} changed; it has unsaved changes, so it is not saved"
            ));
        })?;
    }
    Ok(Some(Applied {
        save: (!unsaved).then_some(at),
        restored,
    }))
}

fn changes_for(
    text: &Text,
    file: &FileDiff,
    swap: Swap,
    log: &ChangeLog,
    clean: Clean,
    eol: ned_text::Eol,
    placement: Option<model::Placement<'_>>,
) -> Result<(ChangeSet, Vec<usize>), usize> {
    match swap {
        Swap::Reject(hunks) => {
            let wanted: Vec<_> = hunks
                .iter()
                .map(|&i| (i, Side::New, model::side(file, &file.hunks[i], Side::Old)))
                .collect();
            let (changes, order) = model::replacements(text, file, &wanted, clean, eol, placement)?;
            // Touching edits coalesce. Each rejection needs a separate inverse.
            if changes.edits().len() != order.len() {
                return Err(order[0]);
            }
            Ok((changes, order))
        }
        Swap::Undo(hunks) => Ok((undo_changes(text, log, hunks)?, Vec::new())),
        Swap::Edited(sides) => {
            let (changes, _) = model::replacements(text, file, &sides, clean, eol, placement)?;
            Ok((changes, Vec::new()))
        }
    }
}

/// Validate every inverse before changing the buffer so a stale hunk cannot leave a partial undo.
fn undo_changes(text: &Text, log: &ChangeLog, hunks: Vec<(usize, Restored)>) -> Result<ChangeSet, usize> {
    let mut changes = ChangeSet::builder(text.len());
    let mut end = 0;
    for (i, saved) in hunks {
        let edit = saved.undo(log, text).ok_or(i)?;
        if edit.at.start < end {
            return Err(i);
        }
        end = edit.at.end;
        changes.replace(edit.at, &edit.text);
    }
    Ok(changes.build())
}

fn worktree_args(from: Side) -> ApplyArgs {
    ApplyArgs {
        target: ApplyTarget::Worktree,
        reverse: from == Side::New,
        conflicts: Conflicts::Fail,
        context: 3,
        ignore_whitespace: false,
    }
}

fn claim(ed: &mut Editor, file: &FileDiff, worktree: &Path, now: SystemTime) {
    for path in buffer::paths(file) {
        attribution::claim(ed, &path.under(worktree), Claimant::Git, now);
    }
}

/// Claim paths before writing so buffer reloads attribute the changes to Git.
/// An empty hunk list means the whole file. Retry conflicts per file so unrelated changes succeed.
async fn through_git(
    core: &AsyncCx,
    ctx: &Ctx,
    files: &[(usize, Vec<usize>)],
    from: Side,
    units: &[Unit],
    done: &mut Done,
) {
    let worktree = &ctx.repo.paths().worktree;
    let claimed = core.update(|cx| {
        let now = SystemTime::now();
        for (index, _) in files {
            claim(cx.editor(), &ctx.diff.files[*index], worktree, now);
        }
    });
    if let Err(err) = claimed {
        done.failed(err.into());
        return;
    }
    // Undo starts at the old side. The changes since then include all hunks still on disk.
    let source = ctx.source(from);
    let check = |file: &FileDiff| {
        file.status == FileStatus::Modified && !file.hunks.is_empty() && model::in_buffer(file)
    };
    let paths: Vec<_> = files
        .iter()
        .map(|(i, _)| &ctx.diff.files[*i])
        .filter(|file| check(file))
        .map(|file| file.path.clone())
        .collect();
    let later = match ctx
        .repo
        .checkpoints()
        .changes_after(source, &paths, CancelToken::detached())
        .await
    {
        Ok(diff) => diff,
        Err(err) => return done.failed(git_error(err)),
    };
    // Classify the same paths in the same order, in one host request.
    let names = paths.iter().map(|p| p.under(worktree)).collect();
    let mut stats = match core.services().vfs.lstat_many_checked(names).await {
        Ok(stats) => stats.into_iter(),
        Err(err) => return done.failed(CmdError::user(err.to_string())),
    };
    let blobs = BlobCache::shared(&ctx.repo);
    let mut patches = Vec::with_capacity(files.len());
    let mut checks = FxHashMap::default();
    let mut reload = Vec::new();
    for (index, hunks) in files {
        let file = &ctx.diff.files[*index];
        let patch = if trashes(file, hunks, from) {
            trash(core, ctx, &blobs, file).await
        } else if check(file) {
            let stat = stats.next().and_then(Result::ok);
            match checked_patch(core, ctx, *index, hunks, from, &later) {
                Ok((patch, check, open)) => {
                    if let Some(b) = open {
                        reload.push((*index, b));
                    }
                    let result = content_patch(core, ctx, patch, from, &check, stat).await;
                    checks.insert(*index, check);
                    result
                }
                Err(err) => Err(err),
            }
        } else {
            patch_of(ctx, *index, hunks, worktree_args(from).reverse).map(Some)
        };
        match patch {
            Ok(Some(patch)) => patches.push((*index, patch)),
            result => done.settle(units, &[*index], result.map(drop)),
        }
    }
    let indices: Vec<usize> = patches.iter().map(|(index, _)| *index).collect();
    let mut all = Vec::with_capacity(patches.iter().map(|(_, patch)| patch.len()).sum());
    for (_, patch) in &patches {
        all.extend_from_slice(patch);
    }
    // A whole rename or mode change can apply to a replacement file without
    // matching a single line. Guard raw patches with their original snapshot,
    // and rebased text patches with the newer blob used for placement.
    let apply = |patch, indices: &[usize]| {
        let mut expected = Vec::new();
        let mut pinned = Vec::new();
        for &index in indices {
            if let Some(check) = checks.get(&index) {
                expected.push(check.clone());
            } else {
                let file = &ctx.diff.files[index];
                let path = match from {
                    Side::New => &file.path,
                    Side::Old => file.orig.as_ref().unwrap_or(&file.path),
                };
                pinned.push(path.clone());
            }
        }
        git_apply(core, ctx, patch, from, expected, pinned)
    };
    let together = apply(Bytes::from(all), &indices).await;
    if patches.len() == 1 || !matches!(&together, Err(err) if patch_conflict(err)) {
        done.settle(units, &indices, together.map_err(git_error));
    } else {
        for (index, patch) in patches {
            let result = apply(patch, &[index]).await;
            done.settle(units, &[index], result.map_err(git_error));
        }
    }
    for (index, b) in reload {
        if done.units.iter().any(|u| u.file == index) {
            let _ = sync::check(core, b).await;
        }
    }
}

/// Git recreates regular files as 644 or 755 (subject to umask). Keep other
/// permissions throughout publication, including while the new file is staged.
async fn content_patch(
    core: &AsyncCx,
    ctx: &Ctx,
    patch: Bytes,
    from: Side,
    check: &DiskCheck,
    stat: Option<Stat>,
) -> Result<Option<Bytes>, CmdError> {
    let path = check.name.under(&ctx.repo.paths().worktree);
    let vfs = &core.services().vfs;
    let changed = || git_error(disk_changed(&check.name));
    let stat = stat.ok_or_else(changed)?;
    if stat.kind != FileKind::File || matches!(stat.mode, 0o644 | 0o755) || stat.windows.is_some() {
        return Ok(Some(patch));
    }
    let cancel = CancelToken::detached();
    let version = save::DiskVersion::read(core, &path, &cancel)
        .await?
        .ok_or_else(changed)?;
    if version.stat() != Some(&stat) || vfs.canonicalize(&path).await.as_ref().ok() != Some(&path) {
        return Err(changed());
    }
    check_disk(&ctx.repo, vfs.as_ref(), std::slice::from_ref(check))
        .await
        .map_err(git_error)?;
    let checkpoints = ctx.repo.checkpoints();
    let bytes = checkpoints
        .patched_contents(&check.name, &check.expected, stat.mode, patch, from == Side::New)
        .await
        .map_err(git_error)?;
    let target = save::WriteTarget::synced(&path, Some(version));
    let (turn, mut request) = target.lock(core, &cancel).await?;
    request.no_follow = true;
    // A Git patch replaces just this name, even if another name is outside the diff.
    request.replace_protected = stat.nlink > 1;
    save::write_in_turn(core, &path, turn, bytes, request)
        .await
        .map_err(|err| CmdError::user(format!("{}: {err}", path.display())))?;
    Ok(None)
}

fn checked_patch(
    core: &AsyncCx,
    ctx: &Ctx,
    index: usize,
    hunks: &[usize],
    from: Side,
    later: &DiffSet,
) -> Result<(Bytes, DiskCheck, Option<BufferId>), CmdError> {
    let file = &ctx.diff.files[index];
    let path = file.path.under(&ctx.repo.paths().worktree);
    let open = core.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.visiting(&path);
        if let Some(b) = b {
            check_clean(ed, b, &path, file)?;
        }
        Ok::<_, CmdError>(b)
    })??;
    let patch = section(ctx, index, |builder, i| {
        builder.undoing_below(later).hunks(i, hunks, from == Side::New)
    })?;
    // Both diffs carry full blob ids. An unchanged path is absent from the second diff.
    let current = later
        .file(&file.path)
        .and_then(|(_, f)| f.blobs())
        .map(|(_, new)| new);
    let original = file
        .blobs()
        .map(|(old, new)| if from == Side::New { new } else { old });
    let oid = current
        .or(original)
        .ok_or_else(|| git_error(disk_changed(&file.path)))?;
    Ok((patch, DiskCheck::content(&file.path, oid), open))
}

/// Git apply uses exit 1 for a patch that does not fit. Fatal errors affect the whole batch.
fn patch_conflict(err: &ned_git::GitError) -> bool {
    matches!(
        err,
        ned_git::GitError::Changed(_)
            | ned_git::GitError::Failed {
                status: ned_proc::ExitStatus::Code(1),
                ..
            }
    )
}

fn trashes(file: &FileDiff, hunks: &[usize], from: Side) -> bool {
    from == Side::New
        && file.status == FileStatus::New
        && (hunks.is_empty() || hunks.len() == file.hunks.len())
}

/// Trash only the exact new blob in the review. Return a reverse patch only if trash is unavailable.
async fn trash(
    core: &AsyncCx,
    ctx: &Ctx,
    blobs: &BlobCache,
    file: &FileDiff,
) -> Result<Option<Bytes>, CmdError> {
    let path = file.path.under(&ctx.repo.paths().worktree);
    let vfs = &core.services().vfs;
    let changed = || CmdError::user(format!("{} changed on disk during the review", path.display()));
    let oid = ned_git::diff_model::blob_ids(file).1.ok_or_else(changed)?;
    // An index line can abbreviate the id. Refuse a missing or ambiguous object.
    let reviewed = blobs
        .stored_id(&oid, CancelToken::detached())
        .await
        .map_err(git_error)?
        .ok_or_else(changed)?;
    let inspect = async || {
        vfs.lstat_many(vec![path.clone()])
            .await
            .pop()
            .flatten()
            .ok_or_else(changed)
    };
    let entry = inspect().await?;
    let matches = match (file.new_mode, entry.stat.kind) {
        (Some(mode @ (0o100644 | 0o100755)), FileKind::File) => {
            if (mode ^ entry.stat.mode) & 0o100 != 0 && git_bool(&ctx.repo, "core.filemode").await? {
                return Err(changed());
            }
            // The checkpoint used git add, including this path's clean filters.
            worktree_id(&ctx.repo, &file.path, true)
                .await
                .map_err(git_error)?
                == reviewed
        }
        (Some(0o120000), FileKind::Symlink) => {
            let target = entry.link_target.as_ref().ok_or_else(changed)?;
            let bytes = Bytes::copy_from_slice(target.as_os_str().as_encoded_bytes());
            matches_blob(&ctx.repo, &reviewed, bytes)
                .await
                .map_err(git_error)?
        }
        (Some(0o120000), FileKind::File) => {
            // With symlinks disabled Git checks out the literal link target in a plain file.
            !git_bool(&ctx.repo, "core.symlinks").await?
                && worktree_id(&ctx.repo, &file.path, false)
                    .await
                    .map_err(git_error)?
                    == reviewed
        }
        _ => return Err(changed()),
    };
    if !matches || inspect().await?.stat != entry.stat {
        return Err(changed());
    }
    // The isolated editor has no access to the desktop trash.
    if !ned_platform::dirs::test_guard_armed()
        && trash_result(vfs.trash(&path).await)
            .map_err(|e| CmdError::user(format!("{}: {e}", path.display())))?
    {
        return Ok(None);
    }
    Ok(Some(removal_patch(file, entry.stat.kind)))
}

async fn git_bool(repo: &RepoHandle, key: &str) -> Result<bool, CmdError> {
    let config = Invocation::read(["config", "--bool", "--default", "true", key]);
    let value = repo
        .run(config, CancelToken::detached())
        .await
        .and_then(|out| out.complete_stdout("config"))
        .map_err(git_error)?;
    Ok(value.trim_ascii() != b"false")
}

/// Git checks the worktree type when reversing a patch even with core.symlinks disabled.
/// Keep the original symlink patch for undo.
fn removal_patch(file: &FileDiff, kind: FileKind) -> Bytes {
    if file.new_mode != Some(0o120000) || kind != FileKind::File {
        return file.raw().clone();
    }
    let mut patch = file.raw().to_vec();
    for line in patch.split_inclusive_mut(|&b| b == b'\n') {
        if line == b"new file mode 120000\n" {
            line.copy_from_slice(b"new file mode 100644\n");
            break;
        }
    }
    Bytes::from(patch)
}

async fn worktree_id(repo: &RepoHandle, path: &RepoPath, filters: bool) -> Result<Arc<str>, GitError> {
    let filter = if filters {
        let mut arg = OsString::from("--path=");
        arg.push(path.to_os_string());
        arg
    } else {
        "--no-filters".into()
    };
    let hash = Invocation::read(["hash-object".into(), filter, "--".into(), path.to_os_string()]);
    blob_id(repo, hash).await
}

async fn blob_id(repo: &RepoHandle, hash: Invocation) -> Result<Arc<str>, GitError> {
    let out = repo
        .run(hash, CancelToken::detached())
        .await?
        .complete_stdout("hash-object")?;
    Ok(Arc::from(String::from_utf8_lossy(out.trim_ascii())))
}

fn trash_result(result: std::io::Result<()>) -> std::io::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::Unsupported => Ok(false),
        Err(err) => Err(err),
    }
}

/// The checkpoint stream drops a cut file entirely. Earlier sections are complete.
fn section(
    ctx: &Ctx,
    index: usize,
    build: impl FnOnce(PatchBuilder<'_>, usize) -> Result<Bytes, ned_git::PatchError>,
) -> Result<Bytes, CmdError> {
    let one;
    let (diff, file) = if ctx.diff.truncated {
        one = DiffSet {
            files: vec![ctx.diff.files[index].clone()],
            truncated: false,
        };
        (&one, 0)
    } else {
        (&*ctx.diff, index)
    };
    build(PatchBuilder::new(diff), file).map_err(|err| CmdError::user(err.to_string()))
}

fn patch_of(ctx: &Ctx, index: usize, hunks: &[usize], reverse: bool) -> Result<Bytes, CmdError> {
    let file = &ctx.diff.files[index];
    if hunks.is_empty() || hunks.len() == file.hunks.len() {
        return Ok(file.raw().clone());
    }
    section(ctx, index, |builder, i| builder.hunks(i, hunks, reverse))
}

/// A partial rename or mode patch can have no context at all. Check the exact
/// intermediate file on the write lane, including on retries.
async fn apply_parts(core: &AsyncCx, buf: BufferId, ctx: &Ctx, group: &[Unit], from: Side) -> CmdResult {
    let index = group[0].file;
    let file = &ctx.diff.files[index];
    let (path, rejected) = core
        .update(|cx| {
            let ed = cx.editor();
            claim(ed, file, &ctx.repo.paths().worktree, SystemTime::now());
            let review = buffer::state(ed, buf)?;
            let path = if group.iter().any(|u| u.part == Some(HunkPart::Rename)) {
                PatchPath::Rename
            } else if review.decisions.restored_name(&review.keyed, index).is_some() {
                PatchPath::Original
            } else {
                PatchPath::New
            };
            let rejected: Vec<_> = (0..file.hunks.len())
                .filter(|&i| {
                    review.decisions.of(&review.keyed, Unit::hunk(index, i)) == model::Decision::Rejected
                })
                .collect();
            Some((path, rejected))
        })?
        .ok_or_else(buffer::not_a_review)?;
    let hunks: Vec<_> = group.iter().filter_map(|u| u.hunk_index()).collect();
    let modes = group.iter().any(|u| u.part == Some(HunkPart::Modes));
    let patch = section(ctx, index, |b, i| b.parts(i, &hunks, &rejected, path, modes))?;
    let old = file.orig.as_ref().unwrap_or(&file.path);
    let (name, other) = match (path, from) {
        (PatchPath::Rename, Side::New) => (&file.path, Some(old)),
        (PatchPath::Rename, Side::Old) => (old, Some(&file.path)),
        (PatchPath::Original, _) => (old, None),
        (PatchPath::New, _) => (&file.path, None),
    };
    let mode = if from == Side::New {
        file.new_mode
    } else {
        file.old_mode
    };
    let mode = mode.filter(|_| modes);
    let expected = expected_entry(core, ctx, index, rejected, false)
        .await
        .map_err(git_error)?
        .oid;
    let check = DiskCheck {
        name: name.clone(),
        other: other.cloned(),
        mode,
        expected,
    };
    git_apply(core, ctx, patch, from, vec![check], Vec::new())
        .await
        .map_err(git_error)
}

fn disk_changed(path: &RepoPath) -> GitError {
    GitError::Changed(format!("{path} changed on disk during the review").into())
}

/// Derive the tree from the pinned diff. Reading the worktree here would accept an
/// outside edit, including an undo of a rejection in the visiting buffer.
pub(super) async fn expected_tree(core: &AsyncCx, buf: BufferId) -> Result<Arc<str>, CmdError> {
    let ctx = ctx(core, buf)?;
    let rejected = core.update(|cx| {
        let ed = cx.editor();
        let review = buffer::state(ed, buf).ok_or_else(buffer::not_a_review)?;
        let mut rejected = Vec::new();
        let mut restored = Vec::new();
        for &unit in review.keyed.units() {
            if review.decisions.of(&review.keyed, unit) != model::Decision::Rejected {
                continue;
            }
            rejected.push(unit);
            if let Some(saved) = review.keyed.key(unit).and_then(|k| review.restored.get(&k)) {
                restored.push((unit.file, saved.clone()));
            }
        }
        for (index, saved) in restored {
            if saved.unsaved(ed) {
                return Err(CmdError::UserLiteral(
                    format!(
                        "{} is not saved: its rejected change is still on disk",
                        ctx.diff.files[index].path
                    )
                    .into(),
                ));
            }
        }
        Ok::<_, CmdError>(rejected)
    })??;
    let mut entries = Vec::new();
    for group in rejected.chunk_by(|a, b| a.file == b.file) {
        let index = group[0].file;
        let file = &ctx.diff.files[index];
        if matches!(file.status, FileStatus::New | FileStatus::Copied) {
            entries.push((file.path.clone(), None));
            continue;
        }
        let rejected = |part| group.iter().any(|u| u.part.is_none() || u.part == Some(part));
        let path = if file.status == FileStatus::Renamed && rejected(HunkPart::Rename) {
            entries.push((file.path.clone(), None));
            file.orig
                .as_ref()
                .ok_or_else(|| git_error(disk_changed(&file.path)))?
        } else {
            &file.path
        };
        let modes = file.status == FileStatus::Deleted || rejected(HunkPart::Modes);
        let hunks = group.iter().filter_map(|u| u.hunk_index()).collect();
        let entry = expected_entry(core, &ctx, index, hunks, modes)
            .await
            .map_err(git_error)?;
        entries.push((path.clone(), Some(entry)));
    }
    ctx.repo
        .checkpoints()
        .tree_with(&ctx.snapshot.tree, &entries, CancelToken::detached())
        .await
        .map_err(git_error)
}

async fn expected_entry(
    core: &AsyncCx,
    ctx: &Ctx,
    index: usize,
    rejected: Vec<usize>,
    restore_mode: bool,
) -> Result<Entry, GitError> {
    let file = &ctx.diff.files[index];
    let changed = || disk_changed(&file.path);
    let mode = if restore_mode {
        file.old_mode
    } else {
        file.new_mode
    };
    // Empty and binary files are reversed whole. Pure renames and mode changes omit the index line.
    if file.hunks.is_empty() {
        if let (Some(mode), Some((old, _))) = (mode, file.blobs()) {
            return Ok(Entry {
                mode,
                oid: Arc::from(old),
            });
        }
        let path = file
            .orig
            .as_ref()
            .unwrap_or(&file.path)
            .under(&ctx.repo.paths().worktree);
        let mut entry = BlobCache::shared(&ctx.repo)
            .interactive()
            .entry(&ctx.snapshot.commit, &path, CancelToken::detached())
            .await?
            .ok_or_else(changed)?;
        entry.mode = mode.unwrap_or(entry.mode);
        return Ok(entry);
    }
    let mode = mode.ok_or_else(changed)?;
    let (old, new) = file.blobs().ok_or_else(changed)?;
    // The checkpoint diff always uses --full-index.
    let oid = if rejected.is_empty() {
        Arc::from(new)
    } else if rejected.len() == file.hunks.len() {
        Arc::from(old)
    } else {
        expected_id(core, ctx, index, rejected, old, new).await?
    };
    Ok(Entry { mode, oid })
}

/// For a partial rejection, splice original bytes into the new blob to preserve line endings.
async fn expected_id(
    core: &AsyncCx,
    ctx: &Ctx,
    index: usize,
    rejected: Vec<usize>,
    old: &str,
    new: &str,
) -> Result<Arc<str>, GitError> {
    let changed = || disk_changed(&ctx.diff.files[index].path);
    let blobs = BlobCache::shared(&ctx.repo).interactive();
    let cancel = CancelToken::detached();
    let before = blobs.stored(old, cancel.clone()).await?.ok_or_else(changed)?;
    let after = blobs.stored(new, cancel.clone()).await?.ok_or_else(changed)?;
    let diff = Arc::clone(&ctx.diff);
    let bytes = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel, move |_| {
            let (old, new) = (Lines::of(before), Lines::of(after));
            let mut bytes = Vec::with_capacity(new.bytes().len());
            let mut next = 0;
            for i in rejected {
                let hunk = &diff.files[index].hunks[i];
                let a = model::first_line(hunk.old);
                let b = model::first_line(hunk.new);
                bytes.extend_from_slice(new.lines(next..b));
                bytes.extend_from_slice(old.lines(a..a + hunk.old.1));
                next = b + hunk.new.1;
            }
            bytes.extend_from_slice(new.lines(next..new.line_count()));
            Bytes::from(bytes)
        })
        .await?;
    let hash = Invocation::read(["hash-object", "--no-filters", "--stdin"]).input(Input::Bytes(bytes));
    blob_id(&ctx.repo, hash).await
}

#[derive(Clone)]
struct DiskCheck {
    name: RepoPath,
    other: Option<RepoPath>,
    mode: Option<u32>,
    expected: Arc<str>,
}

impl DiskCheck {
    fn content(name: &RepoPath, oid: &str) -> Self {
        Self {
            name: name.clone(),
            other: None,
            mode: None,
            expected: Arc::from(oid),
        }
    }
}

/// Check all files in one Git invocation, including the clean filters used for the snapshot.
async fn check_disk(repo: &RepoHandle, vfs: &dyn Vfs, checks: &[DiskCheck]) -> Result<(), GitError> {
    let Some(first) = checks.first() else {
        return Ok(());
    };
    let root = &repo.paths().worktree;
    let inspect = async || {
        let paths = checks.iter().map(|c| c.name.under(root)).collect();
        let stats = vfs
            .lstat_many_checked(paths)
            .await
            .map_err(|_| disk_changed(&first.name))?;
        if stats.len() != checks.len() {
            return Err(disk_changed(&first.name));
        }
        Ok(stats)
    };
    let before = inspect().await?;
    let mut input = String::new();
    for (check, stat) in checks.iter().zip(&before) {
        let stat = stat.as_ref().map_err(|_| disk_changed(&check.name))?;
        if stat.kind != FileKind::File || check.mode.is_some_and(|m| (m ^ stat.mode) & 0o100 != 0) {
            return Err(disk_changed(&check.name));
        }
        input.push_str(&check.name.in_quotes());
        input.push('\n');
    }
    let hash = Invocation::read(["hash-object", "--stdin-paths"]).input(Input::Bytes(input.into()));
    let out = repo
        .run(hash, CancelToken::detached())
        .await?
        .complete_stdout("hash-object")?;
    let mut hashes = out.split(|&byte| byte == b'\n');
    for ((check, was), now) in checks.iter().zip(before).zip(inspect().await?) {
        if now.ok() != was.ok() || hashes.next().map(<[u8]>::trim_ascii) != Some(check.expected.as_bytes()) {
            return Err(disk_changed(&check.name));
        }
        if let Some(other) = &check.other
            && !matches!(vfs.lstat(&other.under(root)).await, Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(disk_changed(other));
        }
    }
    Ok(())
}

/// Git can search for matching context. Recheck the blobs used for placement on the write lane.
async fn git_apply(
    core: &AsyncCx,
    ctx: &Ctx,
    patch: Bytes,
    from: Side,
    checks: Vec<DiskCheck>,
    pinned: Vec<RepoPath>,
) -> Result<(), GitError> {
    if patch.is_empty() {
        return Ok(());
    }
    let mut op = WriteOp::apply(patch, worktree_args(from))?;
    if !checks.is_empty() || !pinned.is_empty() {
        let repo = ctx.repo.clone();
        let vfs = Arc::clone(&core.services().vfs);
        let source = Arc::clone(ctx.source(from));
        let agreed = Arc::new((repo, vfs, checks, pinned, source));
        op = op.only_if(move || {
            let agreed = Arc::clone(&agreed);
            Box::pin(async move {
                let (repo, vfs, checks, pinned, source) = &*agreed;
                repo.checkpoints().check_paths(source, pinned).await?;
                check_disk(repo, vfs.as_ref(), checks).await
            })
        });
    }
    ctx.repo.write(op).await?;
    Ok(())
}

/// Only saved edits can be kept when the diff is refreshed.
pub(crate) async fn commit_checkpoint_edits(
    core: &AsyncCx,
    buf: BufferId,
    listed: &buffer::Listed,
    edits: Vec<FieldEdit>,
) -> CommitReport {
    let read = core.read(|r| {
        let review = buffer::state(r.editor(), buf)?;
        buffer::edited_sides(review, listed, &edits)
    });
    let (Ok(Some(mut edited)), Ok(ctx)) = (read, ctx(core, buf)) else {
        return buffer::refused(&edits, &buffer::not_a_review());
    };
    let mut report = CommitReport::default();
    let mut files: Vec<usize> = edited.iter().map(|e| e.unit.file).collect();
    files.dedup();
    let mut saved = Vec::new();
    let mut applied = Vec::new();
    for index in files {
        let mine: Vec<&buffer::EditedSide> = edited.iter().filter(|e| e.unit.file == index).collect();
        let result = edit_file(core, &ctx, index, &mine).await;
        if result.is_ok() {
            report.applied += mine.iter().map(|e| e.fields.len()).sum::<usize>();
            applied.extend(mine.iter().map(|e| e.unit));
        }
        let (fields, why) = match result {
            Ok(Edited::Saved) => {
                saved.push(index);
                continue;
            }
            Ok(Edited::Unsaved(why)) => (&mut report.unsaved, why),
            Err(err) => (&mut report.rejected, Arc::from(err.to_string())),
        };
        fields.extend(
            mine.iter()
                .flat_map(|e| e.fields.iter().map(|f| (*f, Arc::clone(&why)))),
        );
    }
    edited.retain(|e| saved.contains(&e.unit.file));
    let _ = core.update(|cx| {
        let ed = cx.editor();
        // An earlier keep described the text before the edit.
        buffer::set_decisions(ed, buf, &applied, model::Decision::Pending);
        if let Some(review) = buffer::state_mut(ed, buf) {
            Arc::make_mut(&mut review.edited).extend(edited);
        }
    });
    report
}

enum Edited {
    Saved,
    Unsaved(Arc<str>),
}

/// Once an edit has landed, a failed save must not offer to apply the same fields again.
async fn edit_file(
    core: &AsyncCx,
    ctx: &Ctx,
    index: usize,
    edited: &[&buffer::EditedSide],
) -> Result<Edited, CmdError> {
    let file = &ctx.diff.files[index];
    if !model::in_buffer(file) {
        return Err(CmdError::user(format!("{} cannot be edited here", file.path)));
    }
    let path = file.path.under(&ctx.repo.paths().worktree);
    let b = visit::find_noselect(core, &path, &CancelToken::detached()).await?;
    let sides: Vec<_> = edited
        .iter()
        .filter_map(|e| Some((e.unit.hunk_index()?, Side::New, e.lines.clone())))
        .collect();
    let rule = buffer_rule(core, &ctx.repo, &path, b, file).await?;
    // The BOM in the first line of context is absent from the decoded visit.
    let marked = sides.iter().any(|&(i, ..)| model::needs_checkout(file, i))
        && core.update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            ed.buffers.get(b).is_some_and(|b| b.meta().bom)
        })?;
    let Some(rule) = rule.filter(|_| !marked) else {
        edit_through_git(core, ctx, b, file, sides).await?;
        return Ok(Edited::Saved);
    };
    let applied = in_buffer(core, ctx, b, &path, file, Swap::Edited(sides), rule)
        .await?
        .ok_or_else(|| CmdError::user(format!("{} cannot be edited here", file.path)))?;
    let Some(mut at) = applied.save else {
        return Ok(Edited::Unsaved(Arc::from("unsaved changes")));
    };
    Ok(match save_applied(core, b, &mut at, &path).await {
        Ok(true) => Edited::Saved,
        Ok(false) => Edited::Unsaved(Arc::from(skipped(&path))),
        Err(err) => Edited::Unsaved(Arc::from(err.to_string())),
    })
}

async fn reviewed_blob(ctx: &Ctx, file: &FileDiff) -> Result<Bytes, CmdError> {
    let refused = || git_error(disk_changed(&file.path));
    let (_, oid) = file.blobs().ok_or_else(refused)?;
    BlobCache::shared(&ctx.repo)
        .interactive()
        .stored(oid, CancelToken::detached())
        .await
        .map_err(git_error)?
        .ok_or_else(refused)
}

/// Diff the edited stored text against the reviewed blob so Git can convert the worktree file.
async fn edit_through_git(
    core: &AsyncCx,
    ctx: &Ctx,
    b: BufferId,
    file: &FileDiff,
    sides: Vec<(usize, Side, Vec<SideLine>)>,
) -> CmdResult {
    let refused = || CmdError::user(format!("{} cannot be edited here", file.path));
    let (_, oid) = file.blobs().ok_or_else(refused)?;
    let bytes = reviewed_blob(ctx, file).await?;
    let shown = file.clone();
    let patch = core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            let name = std::str::from_utf8(shown.path.as_bytes()).ok()?;
            let base = Text::from(std::str::from_utf8(&bytes).ok()?);
            let mut changed = base.clone();
            model::replace_sides(&base, &shown, &sides)
                .ok()?
                .apply(&mut changed);
            Some(
                udiff::diff(name, &base, &changed, false)
                    .files
                    .first()?
                    .raw()
                    .clone(),
            )
        })
        .await?
        .ok_or_else(refused)?;
    // This patch was built against the exact stored blob, before Git's checkout conversion.
    let check = DiskCheck::content(&file.path, oid);
    let path = file.path.under(&ctx.repo.paths().worktree);
    core.update(|cx| {
        let ed = cx.editor();
        check_clean(ed, b, &path, file)?;
        attribution::claim(ed, &path, Claimant::Git, SystemTime::now());
        Ok::<_, CmdError>(())
    })??;
    let stat = core.services().vfs.lstat(&path).await.ok();
    if let Some(patch) = content_patch(core, ctx, patch, Side::Old, &check, stat).await? {
        git_apply(core, ctx, patch, Side::Old, vec![check], Vec::new())
            .await
            .map_err(git_error)?;
    }
    let _ = sync::check(core, b).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_git::parse::diff::parse;

    use super::*;

    #[test]
    fn a_worktree_write_rechecks_the_blob_after_placement() {
        use ned_app::headless::{Harness, HarnessOpts, ext};

        let mut h = Harness::new(HarnessOpts {
            services: ext::git::services(),
            files: vec![("two words".into(), "new\n".into())],
            ..HarnessOpts::default()
        })
        .expect("editor");
        let service = h.update(crate::review::checkpoint::git_service);
        let project = h.fixture();
        ext::git::fixture_step(&h, project.dir(), &["init", "-q"]).expect("repository");
        ext::git::block_on(&h, async {
            let repo = service.open(project.dir()).await.expect("open");
            let path = RepoPath::from("two words");
            let oid = worktree_id(&repo, &path, true).await.expect("the observed blob");
            let checks = vec![DiskCheck::content(&path, &oid)];
            check_disk(&repo, h.core().services().vfs.as_ref(), &checks)
                .await
                .expect("unchanged");
            let diff = udiff::diff("two words", &Text::from("old\n"), &Text::from("new\n"), false);
            let patch = diff.files[0].raw().clone();
            let ctx = Ctx {
                repo,
                diff: Arc::new(diff),
                snapshot: buffer::Snapshot::default(),
            };
            project.write("two words", "mine\n").expect("concurrent edit");
            let result = git_apply(h.core(), &ctx, patch, Side::New, checks, Vec::new()).await;
            assert!(matches!(result, Err(GitError::Changed(_))), "{result:?}");
        })
        .expect("Git finished");
        assert_eq!(project.read("two words").as_deref(), Some("mine\n"));
    }

    const DIFF: &str = "diff --git a/agent.txt b/agent.txt\nnew file mode 100644\nindex 0000000..e69de29\n\
--- /dev/null\n+++ b/agent.txt\n@@ -0,0 +1 @@\n+made by the agent\n\
diff --git a/README.md b/README.md\nindex e69de29..d00491f 100644\n--- a/README.md\n+++ b/README.md\n\
@@ -1 +1 @@\n-old\n+new\n";

    #[test]
    fn a_rejected_new_file_goes_to_the_trash_and_nothing_else_does() {
        let diff = parse(&DIFF.as_bytes().to_vec().into());
        let (new, modified) = (&diff.files[0], &diff.files[1]);
        assert_eq!(new.status, FileStatus::New);
        assert!(trashes(new, &[], Side::New), "the whole file, rejected");
        assert!(trashes(new, &[0], Side::New), "all of its hunks");
        assert!(!trashes(new, &[0], Side::Old), "`u` makes it again");
        assert!(!trashes(modified, &[0], Side::New), "a changed file is put back");
    }

    #[test]
    fn only_an_unavailable_trash_permits_removal() {
        use std::io::ErrorKind;
        assert!(!trash_result(Err(ErrorKind::Unsupported.into())).unwrap());
        for kind in [ErrorKind::PermissionDenied, ErrorKind::NotFound, ErrorKind::Other] {
            assert_eq!(trash_result(Err(kind.into())).unwrap_err().kind(), kind);
        }
    }
}
