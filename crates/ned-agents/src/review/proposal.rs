// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Agent proposals use the visiting buffer as their base, including unsaved changes.
//! A review can quote the original file, so `Proposal::withheld` also hides the review from agents.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::LocalBoxFuture;
use ned_api::methods::buffer::{LoadingFile, excluded};
use ned_base::{BufferId, CallerId, CancelToken, Prio};
use ned_core::buffer::lifecycle::{KeepUnsaved, unsaved_copy};
use ned_core::buffer::name::file_name;
use ned_core::buffer::{Buffer, BufferFlags, BufferKind, BufferSpec};
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::files::attribution::{self, Claimant};
use ned_core::files::{Quotes, save, sync, visit};
use ned_core::list::{CommitReport, FieldEdit, editable};
use ned_core::proposal::{
    Proposal, ProposalChange, ProposalOutcome, ProposalResult, ProposalSink, ProposalTarget,
};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor};
use ned_git::parse::diff::DiffSet;
use ned_platform::fs::Bytes;
use ned_text::{ChangeSet, PreparedChange, Text, line_diff};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::oneshot;

use super::apply::Revision;
use super::buffer::{self, ProposalReview, Subject};
use super::model::{self, Decision, Keyed, Side};
use super::udiff;
use crate::acp::fs;

/// Claude writes the file itself after `FILE_SAVED`, so `openDiff` sets `Proposal::writes` to false.
/// Closing a tab answers `close_tab` with `TAB_CLOSED` and the pending `openDiff` with `DIFF_REJECTED`.
pub const OPEN_DIFF: &str = "openDiff";

pub(super) const APPLIED: &str =
    r"The proposal is already in the buffer. Use \[review.finish] to retry the save";

#[derive(Clone, Copy, Debug, Default)]
pub struct ReviewSink;

impl ProposalSink for ReviewSink {
    fn propose(
        &self,
        core: AsyncCx,
        p: Proposal,
    ) -> LocalBoxFuture<'static, Result<ProposalResult, CmdError>> {
        Box::pin(async move { review(&core, p).await })
    }
}

/// The caller can close the tab while the diff is still being computed.
#[derive(Default)]
pub(super) struct Source {
    pub session: Option<ned_base::SessionId>,
    pub tab: Option<CancelToken>,
}

/// Pin the saved text before another proposal can write to the same visit.
pub(super) type Reply = oneshot::Sender<(ProposalResult, Option<Text>)>;

/// A dropped request withdraws only its own review, even during the first render.
struct Waiting<'a> {
    core: &'a CoreSender,
    buf: Option<BufferId>,
    session: Option<ned_base::SessionId>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if let Some(buf) = self.buf {
            let session = self.session;
            self.core
                .apply("review.propose", move |cx| dismiss(cx, buf, session));
        }
    }
}

/// `close_tab` withdraws one tab. Disconnecting withdraws all of the caller's proposals.
pub(crate) fn withdraw(ed: &mut Editor, caller: CallerId, tab: Option<&CancelToken>) -> usize {
    let reviews: Vec<_> = ed
        .buffers
        .iter()
        .map(|(id, _)| id)
        .filter(|&b| {
            buffer::state(ed, b).is_some_and(|review| match &review.subject {
                Subject::Proposal(p) => {
                    p.caller == caller && tab.is_none_or(|t| p.tab.as_ref().is_some_and(|own| own.same(t)))
                }
                Subject::Checkpoint(_) => false,
            })
        })
        .collect();
    for &b in &reviews {
        ed.kill_buffer(b);
    }
    reviews.len()
}

pub(super) struct Base {
    pub(super) text: Text,
    bom: bool,
    name: Arc<str>,
    path: Option<PathBuf>,
    private: Vec<PathBuf>,
    buffer: Option<(BufferId, ned_base::Version)>,
    new_file: bool,
}

/// Private paths include former names and files quoted by other reviews.
fn private_of(buffer: &Buffer) -> Vec<PathBuf> {
    let names = buffer.file.iter().flat_map(|file| {
        [&file.path]
            .into_iter()
            .chain(&file.canonical)
            .chain(&file.former)
    });
    let quoted = buffer
        .ext
        .get::<Quotes>()
        .into_iter()
        .flat_map(|quotes| &quotes.0);
    names
        .filter(|name| excluded(name))
        .chain(quoted)
        .cloned()
        .collect()
}

async fn review(core: &AsyncCx, p: Proposal) -> Result<ProposalResult, CmdError> {
    let report = |err: &CmdError| {
        let _ = core.update(|cx| cx.editor().report_error("review", err));
    };
    let visit = find_base(core, &p.target).await.inspect_err(report)?;
    // The visit reports its own read failure. The caller still gets the original error.
    let base = visit.loaded(core, &p.target).await?;
    let session = core.read(|r| ned_api::server::identity::roles(r.editor())?.caller(p.caller)?.0)?;
    review_from(core, p, base, Source { session, tab: None })
        .await
        .inspect_err(report)
}

pub(crate) async fn ide_review(
    core: &AsyncCx,
    p: Proposal,
    session: Option<ned_base::SessionId>,
    tab: CancelToken,
) -> Result<ProposalResult, CmdError> {
    // An ACP read can see a direct write before the watch reports it.
    if p.writes
        && let ProposalTarget::Path(path) = &p.target
        && let Some(id) = core.update(|cx| {
            let ed = cx.editor();
            let id = ed.buffers.visiting(path)?;
            ed.flush(id);
            (!ed.buffers.get(id)?.unsaved_file()).then_some(id)
        })?
    {
        sync::check(core, id).await?;
    }
    let base = base_of(core, &p.target).await?;
    review_from(
        core,
        p,
        base,
        Source {
            session,
            tab: Some(tab),
        },
    )
    .await
}

pub(super) async fn review_from(
    core: &AsyncCx,
    p: Proposal,
    base: Base,
    source: Source,
) -> Result<ProposalResult, CmdError> {
    let proposed = match p.change {
        ProposalChange::Text(mut text) => {
            // The encoder writes the visit's BOM. Preserve a leading U+FEFF already in the text.
            if p.writes
                && base.bom
                && text.rope().get_char(0) == Some('\u{feff}')
                && base.text.rope().get_char(0) != Some('\u{feff}')
            {
                let mut change = ChangeSet::builder(text.len());
                change.delete(0..'\u{feff}'.len_utf8());
                change.build().apply(&mut text);
            }
            text
        }
        ProposalChange::Edits(changes) => {
            if changes.len_before() != base.text.len() {
                return Err(CmdError::user(
                    "The text changed before the proposal could be reviewed",
                ));
            }
            let mut text = base.text.clone();
            changes.apply(&mut text);
            text
        }
    };
    let (name, old, new, new_file) = (
        Arc::clone(&base.name),
        base.text.clone(),
        proposed.clone(),
        base.new_file,
    );
    let keyed = core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            Keyed::new(udiff::diff(&name, &old, &new, new_file))
        })
        .await?;
    let writes = p.writes;
    if keyed.diff.is_empty() {
        let mut result = unwritten(ProposalOutcome::Accepted);
        if let ProposalTarget::Path(path) = &p.target {
            // An identical proposal against an unsaved buffer still leaves it unsaved.
            let buffer_only = writes
                && core.read(|r| {
                    base.buffer
                        .is_some_and(|(id, _)| r.editor().buffers.get(id).is_some_and(Buffer::unsaved_file))
                })?;
            if !buffer_only {
                check_answer(core, path, &base.text, base.buffer, new_file, None).await?;
                result.bytes = writes.then_some(0);
            }
        }
        return Ok(result);
    }
    let (reply, outcome) = oneshot::channel();
    if source.tab.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Ok(unwritten(ProposalOutcome::Rejected));
    }
    let who = core
        .read(|r| {
            source
                .session
                .and_then(|id| crate::hub::name_of(r.editor(), id))
                .map(Arc::from)
        })?
        .or_else(|| source.tab.as_ref().map(|_| Arc::from("claude")));
    let mut quotes = base.private;
    if p.withheld {
        quotes.extend(base.path.clone());
    }
    // IDE writes promise the entire requested file. Only an existing visit can
    // rebase the edit or run save hooks. Other writes use the reviewed bytes verbatim.
    let verify = (writes && source.tab.is_some() && base.buffer.is_some()).then(|| proposed.clone());
    let review = ProposalReview {
        caller: p.caller,
        session: source.session,
        tab: source.tab,
        display: buffer::ProposalDisplay::New,
        target: p.target,
        writes,
        reason: p.reason,
        who,
        name: base.name,
        path: base.path,
        quotes,
        buffer: base.buffer,
        disk_base: None,
        base: base.text,
        original: proposed.clone(),
        proposed,
        new_file: base.new_file,
        applied: None,
        reply: Some(reply),
    };
    let name = Arc::clone(&review.name);
    let over = review.tab.clone();
    let buf = buffer::create_proposal(core, review, keyed)?;
    let mut waiting = Waiting {
        core: &core.services().core,
        buf: Some(buf),
        session: source.session,
    };
    if let Some(id) = source.session {
        core.update(|cx| fs::opened(cx, id, buf, &name, over))??;
    }
    buffer::render(core, buf).await?;
    core.update(|cx| buffer::show_proposal(cx, buf))??;
    let result = outcome.await;
    // A direct buffer kill can bypass both finish and abort.
    core.update(|cx| dismiss(cx, buf, source.session))?;
    waiting.buf = None;
    let (mut result, saved) = result.unwrap_or_else(|_| (unwritten(ProposalOutcome::Rejected), None));
    if result.bytes.is_some()
        && matches!(result.outcome, ProposalOutcome::Accepted)
        && let Some(requested) = verify
    {
        let saved = saved.ok_or_else(touched)?;
        result.outcome = core
            .services()
            .cpu
            .run(Prio::Interactive, CancelToken::detached(), move |_| {
                if saved == requested {
                    ProposalOutcome::Accepted
                } else {
                    ProposalOutcome::Edited(saved)
                }
            })
            .await?;
    }
    Ok(result)
}

pub(super) async fn base_of(core: &AsyncCx, target: &ProposalTarget) -> Result<Base, CmdError> {
    find_base(core, target).await?.loaded(core, target).await
}

enum Visit {
    Ready(Base),
    Loading(LoadingFile, bool),
}

async fn find_base(core: &AsyncCx, target: &ProposalTarget) -> Result<Visit, CmdError> {
    let (id, file_id, new_file) = match target {
        ProposalTarget::Buffer { id, .. } => (*id, None, false),
        ProposalTarget::Path(path) => {
            save::check_text_destination(core, path, &CancelToken::detached()).await?;
            let stat = file_version(core, path).await?;
            let Some(id) = visit::showing(core, path, stat.as_ref(), &CancelToken::detached()).await? else {
                return disk_base(core, path).await.map(Visit::Ready);
            };
            (id, stat.as_ref().and_then(|s| s.id), stat.is_none())
        }
    };
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(id);
        let b = ed
            .buffers
            .get(id)
            .ok_or_else(|| CmdError::user("The buffer of the proposal is gone"))?;
        if b.is_decrypted() {
            return Err(CmdError::user("Decrypted buffers are read-only"));
        }
        Ok(match LoadingFile::of(b, file_id) {
            Some(file) => Visit::Loading(file, new_file),
            None => Visit::Ready(snapshot(b, target, new_file)),
        })
    })?
}

impl Visit {
    async fn loaded(self, core: &AsyncCx, target: &ProposalTarget) -> Result<Base, CmdError> {
        let (file, new_file) = match self {
            Self::Ready(base) => return Ok(base),
            Self::Loading(file, new_file) => (file, new_file),
        };
        // The loader records later parts as insertions. They must already be in the base.
        visit::wait_loaded(core, file.buffer, &CancelToken::detached()).await?;
        let requested = match target {
            ProposalTarget::Path(path) => Some(path.as_path()),
            ProposalTarget::Buffer { path, .. } => path.as_deref(),
        };
        core.update(|cx| {
            let ed = cx.editor();
            ed.flush(file.buffer);
            let b = file.loaded(ed, requested).ok_or_else(touched)?;
            Ok(snapshot(b, target, new_file))
        })?
    }
}

fn snapshot(buffer: &Buffer, target: &ProposalTarget, new_file: bool) -> Base {
    let path = buffer.file.as_ref().map(|f| f.path.clone());
    let name = match target {
        ProposalTarget::Path(path) => Arc::from(file_name(path).as_ref()),
        ProposalTarget::Buffer { .. } => path.as_deref().and_then(Path::file_name).map_or_else(
            || Arc::clone(buffer.name()),
            |name| Arc::from(name.to_string_lossy().as_ref()),
        ),
    };
    Base {
        text: buffer.text().clone(),
        bom: buffer.meta().bom,
        name,
        path,
        private: private_of(buffer),
        buffer: Some((buffer.id, buffer.version())),
        new_file,
    }
}

async fn disk_base(core: &AsyncCx, path: &Path) -> Result<Base, CmdError> {
    let (text, new_file) = read_file(core, path).await?;
    let real = core.services().vfs.canonicalize(path).await.ok();
    Ok(Base {
        text,
        bom: false,
        name: Arc::from(file_name(path).as_ref()),
        private: real
            .into_iter()
            .chain([path.to_owned()])
            .filter(|name| excluded(name))
            .collect(),
        path: Some(path.to_owned()),
        buffer: None,
        new_file,
    })
}

/// The flag distinguishes a missing file from an empty one.
/// Only a buffer can preserve a non-UTF-8 encoding on write.
async fn read_file(core: &AsyncCx, path: &Path) -> Result<(Text, bool), CmdError> {
    let Some(bytes) = read_bytes(core, path).await? else {
        return Ok((Text::default(), true));
    };
    let text = core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            std::str::from_utf8(&bytes).ok().map(Text::from)
        })
        .await?
        .ok_or_else(|| not_utf8(path))?;
    Ok((text, false))
}

async fn read_bytes(core: &AsyncCx, path: &Path) -> Result<Option<Bytes>, CmdError> {
    let vfs = Arc::clone(&core.services().vfs);
    match vfs.read(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CmdError::user(format!("{}: {err}", path.display()))),
    }
}

pub(crate) fn not_utf8(path: &Path) -> CmdError {
    CmdError::user(format!(
        "{} is not UTF-8: visit it in a buffer, whose encoding keeps it, to review a change of it",
        path.display()
    ))
}

fn unwritten(outcome: ProposalOutcome) -> ProposalResult {
    ProposalResult { outcome, bytes: None }
}

struct Recovery(ned_base::Version, BufferId);

pub(super) fn recover(ed: &mut Editor, buf: BufferId) {
    ed.flush(buf);
    let Some(b) = ed.buffers.get(buf) else { return };
    let Some(Subject::Proposal(p)) = buffer::state(ed, buf).map(|s| &s.subject) else {
        return;
    };
    let version = b.version();
    if let Some(Recovery(at, copy)) = b.ext.get()
        && *at == version
        && ed.buffers.get(*copy).is_some_and(Buffer::untouched_copy)
    {
        return;
    }
    // During a list edit only the displayed diff includes the latest typing.
    let text = if let Some(text) = editable::edited_text(b) {
        text
    } else if p.proposed != p.original {
        p.proposed.clone()
    } else {
        return;
    };
    let quotes = b.ext.get::<Quotes>().cloned();
    let name = crate::acp::buffer::shown(&p.name);
    let spec = BufferSpec::new(&format!("{name} (unsaved proposal)"), BufferKind::File)
        .in_dir(b.dir.clone())
        .with_text(text);
    let copy = unsaved_copy(ed, buf, version, spec);
    if let Some(quotes) = quotes
        && let Some(b) = ed.buffers.get_mut(copy)
    {
        b.ext.insert(quotes);
    }
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.ext.insert(Recovery(version, copy));
    }
}

impl Drop for ProposalReview {
    fn drop(&mut self) {
        // Killing the review after a failed save cannot undo the committed edit.
        if let (Some(reply), Some((_, outcome))) = (self.reply.take(), self.applied.take()) {
            let _ = reply.send((unwritten(outcome), None));
        }
    }
}

pub(super) fn abort(cx: &mut Cx<'_>, buf: BufferId) {
    if let Some(Subject::Proposal(p)) = buffer::state_mut(cx.editor(), buf).map(|s| &mut s.subject)
        && let Some(reply) = p.reply.take()
    {
        close(cx, buf, reply, unwritten(ProposalOutcome::Rejected), None);
    }
}

fn dismiss(cx: &mut Cx<'_>, buf: BufferId, session: Option<ned_base::SessionId>) {
    let next = session.and_then(|id| fs::closed(cx, id, buf));
    buffer::dismiss_proposal(cx, buf, next);
}

fn close(cx: &mut Cx<'_>, buf: BufferId, reply: Reply, result: ProposalResult, saved: Option<Text>) {
    let ed = cx.editor();
    let buffer_only = result.bytes.is_none() && buffer::state(ed, buf).is_some_and(|s| {
        matches!(&s.subject, Subject::Proposal(p) if p.writes && matches!(p.target, ProposalTarget::Path(_)))
    });
    let message = match result.outcome {
        ProposalOutcome::Accepted | ProposalOutcome::Edited(_) if buffer_only => {
            "Proposal applied to the buffer. The file was not saved"
        }
        ProposalOutcome::Accepted => "Proposal accepted",
        ProposalOutcome::Edited(_) => "Proposal accepted in part",
        ProposalOutcome::Rejected if buffer::state(ed, buf).is_some_and(|s| s.applied()) => {
            "Proposal aborted. This leaves the buffer edit in place"
        }
        ProposalOutcome::Rejected => "Proposal rejected",
    };
    let _ = reply.send((result, saved));
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.ext.remove::<KeepUnsaved>();
    }
    let session = buffer::state(ed, buf).and_then(|s| match &s.subject {
        Subject::Proposal(p) => p.session,
        Subject::Checkpoint(_) => None,
    });
    dismiss(cx, buf, session);
    cx.editor().message(message);
}

fn take_reply(ed: &mut Editor, buf: BufferId) -> Result<Reply, CmdError> {
    let answered = || CmdError::user("The proposal was answered meanwhile");
    let Some(Subject::Proposal(p)) = buffer::state_mut(ed, buf).map(|s| &mut s.subject) else {
        return Err(answered());
    };
    let reply = p.reply.take().ok_or_else(answered)?;
    // A turn can end before the core receives the withdrawal, with the receiver still open.
    if reply.is_closed() || p.tab.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Err(CmdError::Cancelled);
    }
    Ok(reply)
}

struct Ending {
    diff: Arc<DiffSet>,
    /// One flag per hunk, or one for a new empty file even though it has no hunks.
    kept: Vec<bool>,
    base: Text,
    proposed: Text,
    original: Text,
    caller: CallerId,
    target: ProposalTarget,
    path: Option<PathBuf>,
    buffer: Option<(BufferId, ned_base::Version)>,
    disk_base: Option<save::DiskVersion>,
    writes: bool,
    new_file: bool,
    applied: Option<(Revision, ProposalOutcome)>,
    generation: u64,
}

/// A failed write leaves the review open for retry.
pub(crate) async fn finish(core: &AsyncCx, buf: BufferId) -> CmdResult {
    core.update(|cx| buffer::check_decision(cx, buf))??;
    let ending = core
        .read(|r| ending(r.editor(), buf))?
        .ok_or_else(buffer::not_a_review)?;
    let _turn = core.update(|cx| buffer::occupy(cx.editor(), buf, ending.generation))??;
    finish_occupied(core, buf, ending).await
}

fn ending(ed: &Editor, buf: BufferId) -> Option<Ending> {
    let review = buffer::state(ed, buf)?;
    let Subject::Proposal(p) = &review.subject else {
        return None;
    };
    let diff = Arc::clone(&review.keyed.diff);
    let kept = review
        .keyed
        .units()
        .iter()
        .map(|&unit| review.decisions.of(&review.keyed, unit) == Decision::Kept)
        .collect();
    Some(Ending {
        diff,
        kept,
        base: p.base.clone(),
        proposed: p.proposed.clone(),
        original: p.original.clone(),
        caller: p.caller,
        target: p.target.clone(),
        path: p.path.clone(),
        buffer: p.buffer,
        // A retry may follow an explicit decision to keep the buffer over a disk conflict.
        disk_base: p.disk_base.as_ref().map(|base| {
            p.buffer
                .and_then(|(id, _)| sync::state(ed, id))
                .and_then(save::DiskVersion::synced)
                .unwrap_or_else(|| base.clone())
        }),
        writes: p.writes,
        new_file: p.new_file,
        applied: p.applied.clone(),
        generation: review.generation,
    })
}

async fn verdict(core: &AsyncCx, ending: &Ending) -> Result<ProposalOutcome, CmdError> {
    if let Some((_, outcome)) = &ending.applied {
        return Ok(outcome.clone());
    }
    let (diff, kept, base, proposed, original) = (
        Arc::clone(&ending.diff),
        ending.kept.clone(),
        ending.base.clone(),
        ending.proposed.clone(),
        ending.original.clone(),
    );
    Ok(core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            outcome_of(&diff, &kept, &base, &proposed, &original)
        })
        .await?)
}

/// A hunk visit can open the file after the proposal took its disk snapshot.
async fn adopt_visit(core: &AsyncCx, ending: &mut Ending) -> CmdResult {
    let ProposalTarget::Path(path) = &ending.target else {
        return Ok(());
    };
    let Some(stat) = file_version(core, path).await? else {
        return Err(changed_on_disk(path));
    };
    let cancel = CancelToken::detached();
    let Some(id) = visit::showing(core, path, Some(&stat), &cancel).await? else {
        return Ok(());
    };
    let (bound, version, text, disk) = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(id);
            let b = ed.buffers.get(id)?;
            let sync = sync::state(ed, id)?;
            if b.flags.contains(BufferFlags::LOADING)
                || b.unsaved_file()
                || sync.is_raw()
                || sync.disk_differs()
            {
                return None;
            }
            let disk = save::DiskVersion::synced(sync)?;
            let bound = b.file.as_ref()?.path.clone();
            Some((bound, b.version(), b.text().clone(), disk))
        })?
        .ok_or_else(touched)?;
    // A decoded buffer can match even when the file's encoding or line endings changed.
    let base = ending.base.clone();
    let disk = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel, move |_| {
            if text != base {
                return None;
            }
            let mut saved = save::DiskVersion::reading(stat);
            for chunk in base.chunks(0..base.len()) {
                saved.update(chunk.as_bytes());
            }
            (saved.finish() == disk).then_some(disk)
        })
        .await?
        .ok_or_else(touched)?;
    ending.path = Some(bound);
    ending.buffer = Some((id, version));
    ending.disk_base = Some(disk);
    Ok(())
}

async fn finish_occupied(core: &AsyncCx, buf: BufferId, mut ending: Ending) -> CmdResult {
    let outcome = verdict(core, &ending).await?;
    if outcome != ProposalOutcome::Rejected {
        let from_disk = ending.buffer.is_none() && !ending.new_file;
        if from_disk {
            adopt_visit(core, &mut ending).await?;
        }
        // Check the disk snapshot before applying any change to a newly visited buffer.
        if !ending.writes || (from_disk && ending.buffer.is_some()) {
            let ProposalTarget::Path(path) = &ending.target else {
                return Err(touched());
            };
            check_answer(
                core,
                path,
                &ending.base,
                ending.buffer,
                ending.new_file,
                ending.disk_base.as_ref(),
            )
            .await?;
        }
    }
    // Once the write starts, closing the review must not send a rejection for a change that lands.
    let reply = core.update(|cx| take_reply(cx.editor(), buf))??;
    let written = if ending.writes {
        write(core, &mut ending, &outcome).await
    } else {
        Ok(None)
    };
    let bytes = match written {
        Ok(bytes) => bytes,
        Err(err) => {
            let err = if ending.applied.is_some() {
                let retry = core.read(|r| {
                    ned_core::keymap::describe::substitute_keys(r.editor(), buf, APPLIED).into_owned()
                })?;
                CmdError::UserLiteral(format!("Save failed. {retry}. {err}").into())
            } else {
                err
            };
            let adopted = core.update(|cx| {
                if let Some(Subject::Proposal(p)) =
                    buffer::state_mut(cx.editor(), buf).map(|s| &mut s.subject)
                {
                    let adopted = ending.applied.is_some() && p.buffer.is_none();
                    if ending.applied.is_some() {
                        // A retry must save the same buffer, even if it was first opened during review.
                        p.buffer = ending.buffer;
                        p.disk_base = ending.disk_base;
                        p.path = ending.path;
                    }
                    p.applied = ending.applied;
                    p.reply = Some(reply);
                    return adopted;
                }
                if ending.applied.is_some() {
                    let _ = reply.send((unwritten(outcome), None));
                }
                false
            })?;
            if adopted {
                // Bind the old path targets to the buffer and its pre-edit revision.
                let _ = buffer::render(core, buf).await;
            }
            return Err(err);
        }
    };
    core.update(|cx| {
        // The sync base is the encoded write's text even if typing resumed during the save.
        let saved = ending
            .buffer
            .filter(|_| bytes.is_some())
            .and_then(|(id, _)| sync::state(cx.editor(), id).map(|s| s.base().clone()));
        close(cx, buf, reply, ProposalResult { outcome, bytes }, saved);
        if bytes.is_none()
            && ending.applied.is_some()
            && let Some(path) = &ending.path
        {
            cx.editor().message_literal(super::apply::skipped(path));
        }
    })?;
    Ok(())
}

fn outcome_of(
    diff: &DiffSet,
    kept: &[bool],
    base: &Text,
    proposed: &Text,
    original: &Text,
) -> ProposalOutcome {
    let count = kept.iter().filter(|k| **k).count();
    if count == 0 {
        return ProposalOutcome::Rejected;
    }
    if count == kept.len() && proposed == original {
        return ProposalOutcome::Accepted;
    }
    let Some(file) = diff.files.first() else {
        return ProposalOutcome::Edited(base.clone());
    };
    let text = model::splice(base, file, |i, h| {
        kept.get(i)
            .copied()
            .unwrap_or(false)
            .then(|| model::side(file, h, Side::New))
    });
    ProposalOutcome::Edited(Text::from(text.as_str()))
}

/// Only path requests may save, and only if the buffer had no unsaved user changes.
async fn write(
    core: &AsyncCx,
    ending: &mut Ending,
    outcome: &ProposalOutcome,
) -> Result<Option<usize>, CmdError> {
    let text = match outcome {
        ProposalOutcome::Accepted => ending.original.clone(),
        ProposalOutcome::Edited(text) => text.clone(),
        ProposalOutcome::Rejected => return Ok(None),
    };
    let Some((b, version)) = ending.buffer else {
        let path = ending
            .path
            .as_deref()
            .ok_or_else(|| CmdError::user("The proposal names no file"))?;
        return into_file(core, path, &ending.base, ending.new_file, text, ending.caller)
            .await
            .map(Some);
    };
    if ending.applied.is_none() {
        let (unsaved, at) = into_buffer(core, b, version, ending, text).await?;
        if unsaved || !matches!(ending.target, ProposalTarget::Path(_)) {
            return Ok(None);
        }
        ending.applied = Some((at, outcome.clone()));
    }
    let (at, _) = ending.applied.as_mut().ok_or_else(touched)?;
    let path = ending.path.as_deref().ok_or_else(touched)?;
    let ProposalTarget::Path(requested) = &ending.target else {
        return Err(touched());
    };
    at.save(
        core,
        b,
        path,
        requested,
        !ending.new_file,
        ending.disk_base.as_ref(),
    )
    .await
}

async fn into_buffer(
    core: &AsyncCx,
    b: BufferId,
    version: ned_base::Version,
    ending: &Ending,
    text: Text,
) -> Result<(bool, Revision), CmdError> {
    let (now, at, since) = core
        .update(|cx| {
            cx.editor().flush(b);
            let buffer = cx.editor().buffers.get(b)?;
            let since = (buffer.version() != version).then(|| buffer.changes().since(version));
            Some((buffer.text().clone(), buffer.version(), since))
        })?
        .ok_or_else(|| CmdError::user("The proposal's buffer is gone"))?;
    let since = match since {
        None => None,
        Some(Some(since)) => Some(since),
        Some(None) => return Err(touched()),
    };
    let base = ending.base.clone();
    // The diff can scan the entire buffer even for a small proposal.
    let prepared = core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            let changes = line_diff(&base, &text);
            let changes: ChangeSet = match since {
                None => changes,
                Some(since) => model::rebase(&base, &changes, &since)?,
            };
            Some(PreparedChange::from_edits(&now, at, changes))
        })
        .await?
        .ok_or_else(touched)?;
    let path = match &ending.target {
        ProposalTarget::Path(requested) => {
            let path = ending.path.as_deref().ok_or_else(touched)?;
            if file_version(core, path).await?.is_none() != ending.new_file {
                return Err(changed_on_disk(path));
            }
            if requested != path {
                let mut file = core
                    .read(|r| save::EditedFile::of(r.editor().buffers.get(b)?))?
                    .ok_or_else(touched)?;
                file.include(requested);
                file.check_names(core, &CancelToken::detached()).await?;
            }
            Some(path)
        }
        ProposalTarget::Buffer { path, .. } => path.as_deref(),
    };
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        if let Some(path) = path
            && ed.buffers.visiting(path) != Some(b)
        {
            return Err(touched());
        }
        let buffer = ed.buffers.get(b).ok_or_else(touched)?;
        let unsaved = buffer.unsaved_file();
        if let Some(base) = &ending.disk_base
            && (unsaved
                || buffer.version() != version
                || sync::state(ed, b).and_then(save::DiskVersion::synced).as_ref() != Some(base))
        {
            return Err(touched());
        }
        let form = buffer.form();
        let mut tx = cx
            .edit_with(b, Origin::Api(ending.caller), Caps::empty())
            .map_err(|err| CmdError::user(err.to_string()))?;
        tx.apply_prepared(prepared).map_err(|err| {
            err.on_stale(|| CmdError::user("The buffer changed while the proposal was applied"))
        })?;
        // One undo step of the caller's, and the buffer is modified before a save looks at it.
        commit_buffer(cx, b);
        let version = cx.editor().buffers.get(b).ok_or_else(touched)?.version();
        Ok((unsaved, Revision { version, form }))
    })?
}

fn touched() -> CmdError {
    CmdError::user("The text changed where the proposal changes it: reject it, or have it proposed again")
}

fn changed_on_disk(path: &Path) -> CmdError {
    CmdError::user(format!(
        "{} changed on disk during the review: reject the proposal, or have it proposed again",
        path.display()
    ))
}

pub(super) async fn file_version(
    core: &AsyncCx,
    path: &Path,
) -> Result<Option<ned_platform::fs::Stat>, CmdError> {
    ned_platform::fs::if_present(core.services().vfs.stat(path).await)
        .map_err(|e| CmdError::user(format!("{}: {e}", path.display())))
}

/// Verify the saved file before approving a replacement or adopting a later visit.
async fn check_answer(
    core: &AsyncCx,
    path: &Path,
    base: &Text,
    buffer: Option<(BufferId, ned_base::Version)>,
    new_file: bool,
    disk_base: Option<&save::DiskVersion>,
) -> CmdResult {
    let cancel = CancelToken::detached();
    let stat = file_version(core, path).await?;
    let _turn = save::write_turn(core, path, stat.as_ref(), &cancel).await?;
    if stat.is_none() != new_file || new_file && !base.is_empty() {
        return Err(changed_on_disk(path));
    }
    let disk = if buffer.is_some() {
        // The saved bytes can include an encoding or line endings absent from the buffer.
        save::DiskVersion::read(core, path, &cancel).await?
    } else {
        if !new_file {
            let bytes = read_bytes(core, path)
                .await?
                .ok_or_else(|| changed_on_disk(path))?;
            let base = base.clone();
            let same = core
                .services()
                .cpu
                .run(Prio::Interactive, cancel.clone(), move |_| {
                    model::same_bytes(&base, 0..base.len(), &bytes)
                })
                .await?;
            if !same {
                return Err(changed_on_disk(path));
            }
        }
        None
    };
    if disk_base.is_some_and(|base| disk.as_ref() != Some(base)) || file_version(core, path).await? != stat {
        return Err(changed_on_disk(path));
    }
    if visit::showing(core, path, stat.as_ref(), &cancel).await? != buffer.map(|(id, _)| id) {
        return Err(touched());
    }
    core.update(|cx| {
        if let Some((id, version)) = buffer {
            let ed = cx.editor();
            ed.flush(id);
            let b = ed.buffers.get(id).ok_or_else(touched)?;
            let sync = sync::state(ed, id).ok_or_else(touched)?;
            if b.unsaved_file() || sync.is_raw() {
                return Err(touched());
            }
            if b.version() != version
                || disk.is_none() != new_file
                || sync.conflict().is_some()
                || save::DiskVersion::synced(sync) != disk
            {
                return Err(changed_on_disk(path));
            }
        }
        Ok(())
    })?
}

async fn into_file(
    core: &AsyncCx,
    path: &Path,
    base: &Text,
    new_file: bool,
    text: Text,
    caller: CallerId,
) -> Result<usize, CmdError> {
    let vfs = &core.services().vfs;
    let changed = || changed_on_disk(path);
    if new_file && let Some(parent) = path.parent() {
        vfs.create_dir_all(parent)
            .await
            .map_err(|e| CmdError::user(format!("cannot write {}: {e}", path.display())))?;
    }
    let before = file_version(core, path).await?;
    let now = read_bytes(core, path).await?;
    let base = base.clone();
    let (version, bytes) = core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            let version = match (before, now) {
                (Some(stat), Some(bytes)) if !new_file && model::same_bytes(&base, 0..base.len(), &bytes) => {
                    Some(save::DiskVersion::of(stat, &bytes))
                }
                (None, None) if new_file => None,
                _ => return None,
            };
            Some((
                version,
                Bytes::from(text.slice(0..text.len()).to_cow().into_owned()),
            ))
        })
        .await?
        .ok_or_else(changed)?;
    let target = save::WriteTarget::synced(path, version);
    let cancel = CancelToken::detached();
    let (turn, request) = target.lock(core, &cancel).await.map_err(|_| changed())?;
    save::check_text_destination(core, path, &cancel).await?;
    if visit::showing(core, path, target.stat(), &cancel)
        .await?
        .is_some()
    {
        return Err(touched());
    }
    core.update(|cx| {
        attribution::claim(cx.editor(), path, Claimant::Api(caller), SystemTime::now());
    })?;
    let len = bytes.len();
    match save::write_in_turn(core, path, turn, bytes, request).await {
        Err(err) if ned_platform::fs::not_as_expected(&err) => return Err(changed()),
        saved => saved.map_err(|err| CmdError::user(format!("cannot write {}: {err}", path.display())))?,
    };
    Ok(len)
}

/// Never replace live fields with a diff that would discard a correction or accept a rejected change.
pub(crate) async fn commit_edits(
    core: &AsyncCx,
    buf: BufferId,
    listed: &buffer::Listed,
    edits: Vec<FieldEdit>,
) -> CommitReport {
    let read = core.read(|r| {
        let review = buffer::state(r.editor(), buf)?;
        let Subject::Proposal(p) = &review.subject else {
            return None;
        };
        let edited = buffer::edited_sides(review, listed, &edits)?;
        Some((
            Arc::clone(&review.keyed),
            review.decisions.clone(),
            edited,
            p.base.clone(),
            Arc::clone(&p.name),
            p.new_file,
        ))
    });
    let Ok(Some((before, decisions, mut edited, base, name, new_file))) = read else {
        return buffer::refused(&edits, &buffer::not_a_review());
    };
    let applied = edited.iter().map(|e| e.fields.len()).sum();
    let computed = core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            let file = before.diff.files.first().ok_or_else(buffer::not_a_review)?;
            let by_unit: FxHashMap<_, _> = edited.iter().enumerate().map(|(i, e)| (e.unit, i)).collect();
            let proposed = model::splice(&base, file, |i, h| {
                let unit = before.units()[i];
                if let Some(&index) = by_unit.get(&unit) {
                    return Some(edited[index].lines.clone());
                }
                let lines = model::side(file, h, Side::New);
                if decisions.of(&before, unit) == Decision::Kept {
                    edited.push(buffer::EditedSide {
                        unit,
                        lines: lines.clone(),
                        fields: Vec::new(),
                    });
                }
                Some(lines)
            });
            let proposed = Text::from(proposed.as_str());
            let keyed = Keyed::new(udiff::diff(&name, &base, &proposed, new_file));
            let kept = buffer::matching_edits(&before.diff, &edited, &keyed);
            let known: FxHashSet<_> = before
                .units()
                .iter()
                .filter_map(|&u| before.key(u))
                .chain(kept.iter().filter_map(|&u| keyed.key(u)))
                .collect();
            if keyed
                .units()
                .iter()
                .any(|&u| u.hunk_index().is_some() && keyed.key(u).is_none_or(|k| !known.contains(&k)))
            {
                return Err(CmdError::user(
                    "This edit joins a hunk that is not kept: keep that hunk first",
                ));
            }
            Ok((proposed, keyed, kept))
        })
        .await;
    let (proposed, keyed, kept) = match computed {
        Ok(Ok(changes)) => changes,
        Ok(Err(why)) => {
            // The list's commit summary only gives the count. Keep the reason in Messages.
            let _ = core.update(|cx| cx.editor().report_error("review", &why));
            return buffer::refused(&edits, &why);
        }
        Err(_) => return buffer::refused(&edits, &buffer::not_a_review()),
    };
    let _ = core.update(|cx| {
        let ed = cx.editor();
        if let Some(Subject::Proposal(p)) = buffer::state_mut(ed, buf).map(|s| &mut s.subject) {
            p.proposed = proposed;
        }
        buffer::replace_diff(ed, buf, keyed, &kept);
    });
    CommitReport {
        applied,
        rejected: Vec::new(),
        unsaved: Vec::new(),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.proposal_sink(Rc::new(ReviewSink));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_app::headless::{Harness, HarnessOpts};

    fn editor() -> Harness {
        let mut h = Harness::new(HarnessOpts {
            files: vec![("code.txt".into(), "before\n".into())],
            ..Default::default()
        })
        .expect("editor");
        h.update(buffer::register_test_faces);
        h
    }

    fn proposal(h: &Harness) -> Proposal {
        Proposal {
            caller: CallerId::default(),
            target: ProposalTarget::Path(h.path("code.txt")),
            reason: Arc::from("test"),
            change: ProposalChange::Text(Text::from("after\n")),
            writes: false,
            withheld: false,
        }
    }

    fn reviews(ed: &Editor) -> Vec<BufferId> {
        ed.buffers
            .iter()
            .filter_map(|(b, _)| buffer::state(ed, b).map(|_| b))
            .collect()
    }

    fn visit_code(h: &mut Harness) -> BufferId {
        let path = h.path("code.txt");
        h.run("visit", move |core| async move {
            visit::find_noselect(&core, &path, &CancelToken::detached()).await
        })
        .expect("visited")
        .expect("buffer")
    }

    fn keep_first(ed: &mut Editor) -> BufferId {
        let buf = reviews(ed)[0];
        let review = buffer::state_mut(ed, buf).expect("proposal");
        let unit = review.keyed.units()[0];
        review.decisions.set(&review.keyed, unit, Decision::Kept);
        buf
    }

    #[test]
    fn inspecting_a_file_during_review_allows_both_kinds_of_acceptance() {
        for writes in [true, false] {
            let mut h = editor();
            let mut p = proposal(&h);
            p.writes = writes;
            h.run("open", move |core| async move {
                ide_review(&core, p, None, CancelToken::detached()).await
            });
            visit_code(&mut h);
            let buf = h.update(|cx| keep_first(cx.editor()));
            h.run("finish", move |core| async move { finish(&core, buf).await })
                .expect("finished")
                .expect("accepted");
            let expected = if writes { "after\n" } else { "before\n" };
            assert_eq!(h.buffer("code.txt"), expected);
            assert_eq!(h.fixture().read("code.txt").as_deref(), Some(expected));
        }
    }

    #[test]
    fn an_acp_write_uses_the_disk_edit_before_the_watch_debounce() {
        let mut h = editor();
        visit_code(&mut h);
        let mut p = proposal(&h);
        p.writes = true;
        h.fixture().write("code.txt", "first\n").unwrap();
        h.run("open", move |core| async move {
            ide_review(&core, p, None, CancelToken::detached()).await
        });
        let buf = h.update(|cx| keep_first(cx.editor()));
        h.update(|cx| {
            let review = buffer::state(cx.editor(), buf).unwrap();
            let Subject::Proposal(p) = &review.subject else {
                panic!("expected proposal")
            };
            assert_eq!(p.base, Text::from("first\n"));
        });
        h.run("finish", move |core| async move { finish(&core, buf).await })
            .unwrap()
            .unwrap();
        assert_eq!(h.fixture().read("code.txt").as_deref(), Some("after\n"));
    }

    #[test]
    fn a_rebased_write_reports_the_saved_text_even_after_a_retry() {
        use ned_base::WireId;
        use ned_core::files::conflict::{Resolution, resolve};

        for retry in [false, true] {
            let mut h = editor();
            let before = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n";
            h.fixture().write("code.txt", before).unwrap();
            let file = visit_code(&mut h);
            let answers = Rc::new(std::cell::RefCell::new(Vec::new()));
            for (id, change) in [(1, before.replace('a', "A")), (2, before.replace('l', "L"))] {
                let mut p = proposal(&h);
                p.caller = CallerId::from_wire((1 << 32) | id).unwrap();
                p.writes = true;
                p.change = ProposalChange::Text(Text::from(change.as_str()));
                let got = Rc::clone(&answers);
                h.run("propose", move |core| async move {
                    let answer = ide_review(&core, p, None, CancelToken::detached()).await.unwrap();
                    got.borrow_mut().push(answer.outcome);
                });
            }
            let first = h.update(|cx| keep_first(cx.editor()));
            h.run("first", move |core| async move { finish(&core, first).await })
                .unwrap()
                .unwrap();
            let second = h.update(|cx| keep_first(cx.editor()));
            if retry {
                let turn = h
                    .run("hold", move |core| async move {
                        save::save_turn(&core, file, &CancelToken::detached())
                            .await
                            .unwrap()
                    })
                    .unwrap();
                assert!(
                    h.run("second", move |core| async move { finish(&core, second).await })
                        .is_none()
                );
                h.fixture().write("code.txt", "outside\n").unwrap();
                drop(turn);
                h.settle();
                assert!(h.update(|cx| buffer::state(cx.editor(), second).unwrap().applied()));
                h.run("resolve", move |core| async move {
                    resolve(&core, file, Resolution::KeepBuffer, &CancelToken::detached()).await
                })
                .unwrap()
                .unwrap();
            }
            h.run("second", move |core| async move { finish(&core, second).await })
                .unwrap()
                .unwrap();
            h.settle();
            let saved = "A\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nL\n";
            assert_eq!(h.fixture().read("code.txt").as_deref(), Some(saved));
            assert_eq!(
                *answers.borrow(),
                [
                    ProposalOutcome::Accepted,
                    ProposalOutcome::Edited(Text::from(saved))
                ]
            );
        }
    }

    #[test]
    fn a_partial_write_after_inspection_preserves_rejected_whitespace() {
        let mut h = editor();
        let before = "before\na\nb\nc\nd\ne\nf\ng\nh\nkeep  ";
        let expected = "after\na\nb\nc\nd\ne\nf\ng\nh\nkeep  ";
        h.fixture().write("code.txt", before).unwrap();
        let mut p = proposal(&h);
        p.writes = true;
        p.change = ProposalChange::Text(Text::from("after\na\nb\nc\nd\ne\nf\ng\nh\nreplace\n"));
        h.run("review", move |core| async move { review(&core, p).await });
        let file = visit_code(&mut h);
        let buf = h.update(|cx| {
            let buf = keep_first(cx.editor());
            let r = buffer::state_mut(cx.editor(), buf).unwrap();
            r.decisions.set(&r.keyed, r.keyed.units()[1], Decision::Rejected);
            buf
        });
        h.run("finish", move |core| async move { finish(&core, buf).await })
            .unwrap()
            .unwrap();
        assert_eq!(h.fixture().read("code.txt").as_deref(), Some(expected));
        assert_eq!(h.buffer("code.txt"), expected);
        h.update(|cx| {
            let ed = cx.editor();
            ed.flush(file);
            assert!(!ed.buffers.get(file).unwrap().unsaved_file());
            let view = ned_core::list::target::selected_window(ed).unwrap();
            let view = ed.show_buffer(view, file);
            ned_core::edit::commit::undo(cx, view, 1, false).unwrap();
        });
        assert_eq!(h.buffer("code.txt"), before);
    }

    #[test]
    fn a_bom_rewrite_after_adoption_invalidates_the_answer() {
        let mut h = editor();
        let p = proposal(&h);
        h.run("review", move |core| async move { review(&core, p).await });
        let file = visit_code(&mut h);
        let mut end = h.update(|cx| {
            let buf = keep_first(cx.editor());
            ending(cx.editor(), buf).unwrap()
        });
        let end = h
            .run("adopt", move |core| async move {
                adopt_visit(&core, &mut end).await.unwrap();
                end
            })
            .unwrap();
        let path = h.path("code.txt");
        h.fixture().write("code.txt", "\u{feff}before\n").unwrap();
        let answer = h.run("answer", move |core| async move {
            sync::check(&core, file).await.unwrap();
            core.read(|r| {
                let b = r.editor().buffers.get(file).unwrap();
                assert_eq!(end.buffer, Some((file, b.version())));
                assert!(b.meta().bom);
            })
            .unwrap();
            check_answer(&core, &path, &end.base, end.buffer, false, end.disk_base.as_ref()).await
        });
        assert!(answer.unwrap().is_err());
    }

    fn visit_hunk(h: &mut Harness, index: usize) -> usize {
        use ned_core::list::{Visit, target};

        let (buf, key) = h.update(|cx| {
            let ed = cx.editor();
            let buf = reviews(ed)[0];
            ed.flush(buf);
            let items = &ed.buffers.get(buf).unwrap().items;
            let unit = model::Unit::hunk(0, index);
            let key = items.first(|_, item| buffer::unit_ref(item).is_some_and(|r| r.unit == unit));
            (buf, key.expect("hunk"))
        });
        h.run("visit", move |core| async move {
            target::visit_item(&core, buf, key, Visit::Here).await
        })
        .unwrap()
        .unwrap();
        h.update(|cx| {
            let ed = cx.editor();
            let view = target::selected_window(ed).unwrap();
            let file = ed.buffers.by_name("code.txt").unwrap();
            ed.flush(file);
            assert_eq!(ed.views[view].buffer, file);
            ed.views[view].sels.primary().head
        })
    }

    #[test]
    fn a_later_hunk_visits_its_original_line_with_or_without_a_buffer() {
        for open in [false, true] {
            let mut h = editor();
            let before = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n";
            h.fixture().write("code.txt", before).expect("base");
            if open {
                visit_code(&mut h);
            }
            let mut p = proposal(&h);
            p.change = ProposalChange::Text(Text::from("new\na\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nL\n"));
            h.run("review", move |core| async move { review(&core, p).await });
            assert_eq!(visit_hunk(&mut h, 1), before.find('i').unwrap());
        }
    }

    #[test]
    fn a_first_visit_after_a_failed_save_follows_only_kept_insertions() {
        for open in [false, true] {
            let mut h = editor();
            let before = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\nm\nn\no\np\nq\nr\ns\nt\nu\nv\n";
            h.fixture().write("code.txt", before).unwrap();
            let file = open.then(|| visit_code(&mut h));
            let mut p = proposal(&h);
            p.writes = true;
            let proposed = format!("new\n{}", before.replace('k', "skip\nk").replace('v', "V"));
            p.change = ProposalChange::Text(Text::from(proposed.as_str()));
            h.run("review", move |core| async move { review(&core, p).await });
            let file = file.unwrap_or_else(|| visit_code(&mut h));
            let buf = h.update(|cx| {
                let buf = keep_first(cx.editor());
                let r = buffer::state_mut(cx.editor(), buf).unwrap();
                r.decisions.set(&r.keyed, r.keyed.units()[1], Decision::Rejected);
                r.decisions.set(&r.keyed, r.keyed.units()[2], Decision::Kept);
                buf
            });
            let turn = h
                .run("hold", move |core| async move {
                    save::save_turn(&core, file, &CancelToken::detached())
                        .await
                        .unwrap()
                })
                .unwrap();
            assert!(
                h.run("finish", move |core| async move { finish(&core, buf).await })
                    .is_none()
            );
            let expected = format!("new\n{}", before.replace('v', "V"));
            assert_eq!(h.buffer("code.txt"), expected);
            h.fixture().write("code.txt", "outside\n").unwrap();
            drop(turn);
            h.settle();
            assert!(h.update(|cx| buffer::state(cx.editor(), buf).unwrap().applied()));
            assert_eq!(visit_hunk(&mut h, 2), expected.find('s').unwrap());
            h.run(
                "refresh",
                move |core| async move { buffer::render(&core, buf).await },
            )
            .unwrap()
            .unwrap();
            assert_eq!(visit_hunk(&mut h, 2), expected.find('s').unwrap());
            h.run("retry", move |core| async move {
                use ned_core::files::conflict::{Resolution, resolve};
                resolve(&core, file, Resolution::KeepBuffer, &CancelToken::detached()).await?;
                finish(&core, buf).await
            })
            .unwrap()
            .unwrap();
            assert_eq!(h.fixture().read("code.txt").as_deref(), Some(expected.as_str()));
        }
    }

    #[test]
    fn accepting_a_proposal_leaves_a_pending_encoding_for_the_user_to_save() {
        let mut h = editor();
        let mut p = proposal(&h);
        p.writes = true;
        let path = h.path("code.txt");
        let file = h
            .run("visit", move |core| async move {
                let cancel = CancelToken::detached();
                let b = visit::find_noselect(&core, &path, &cancel).await.unwrap();
                ned_core::files::encoding::set_encoding(&core, b, "utf-16le", &cancel)
                    .await
                    .unwrap();
                b
            })
            .unwrap();
        h.run("review", move |core| async move { review(&core, p).await });
        let buf = h.update(|cx| keep_first(cx.editor()));
        h.run("finish", move |core| async move { finish(&core, buf).await })
            .unwrap()
            .unwrap();
        h.update(|cx| {
            let ed = cx.editor();
            ed.flush(file);
            let b = ed.buffers.get(file).unwrap();
            assert_eq!(b.text(), &Text::from("after\n"));
            assert!(b.unsaved_file());
        });
        assert_eq!(h.fixture().read("code.txt").as_deref(), Some("before\n"));
    }

    #[test]
    fn open_diff_cannot_approve_an_older_copy_of_another_line() {
        for visited in [false, true] {
            let mut h = editor();
            h.fixture().write("code.txt", "before\nsecond\n").expect("base");
            let file = visited.then(|| visit_code(&mut h));
            let mut p = proposal(&h);
            p.change = ProposalChange::Text(Text::from("after\nsecond\n"));
            assert!(
                h.run("open", move |core| async move {
                    ide_review(&core, p, None, CancelToken::detached()).await
                })
                .is_none()
            );
            let buf = h.update(|cx| keep_first(cx.editor()));
            if let Some(file) = file {
                h.update(|cx| {
                    cx.edit(file)
                        .expect("writable")
                        .replace(7..13, "latest")
                        .expect("edit")
                });
                h.run("save", move |core| async move {
                    save::save(&core, file, &CancelToken::detached()).await
                })
                .expect("saved")
                .expect("save");
            } else {
                h.fixture()
                    .write("code.txt", "before\nlatest\n")
                    .expect("external save");
            }
            let result = h.run("finish", move |core| async move { finish(&core, buf).await });
            assert!(result.expect("finish").is_err());
            h.update(|cx| {
                let ed = cx.editor();
                let review = buffer::state(ed, buf).expect("still reviewing");
                assert!(matches!(&review.subject, Subject::Proposal(p) if p.reply.is_some()));
                abort(cx, buf);
            });
        }
    }

    #[test]
    fn even_an_empty_open_diff_checks_the_saved_text() {
        let mut h = editor();
        let mut p = proposal(&h);
        let (p, base) = h
            .run("base", move |core| async move {
                let base = base_of(&core, &p.target).await.expect("base");
                p.change = ProposalChange::Text(base.text.clone());
                (p, base)
            })
            .expect("base read");
        h.fixture().write("code.txt", "latest\n").expect("external save");
        let result = h.run("open", move |core| async move {
            review_from(&core, p, base, Source::default()).await
        });
        assert!(result.expect("empty diff").is_err());
    }

    #[test]
    fn cancelling_one_call_withdraws_only_its_review() {
        let mut h = editor();
        let mut p = proposal(&h);
        p.writes = true;
        let sender = h.core().services().core.clone();
        let start = |p: Proposal| {
            sender.spawn_call(Origin::Api(p.caller), move |core| {
                Box::pin(async move { review(&core, p).await.is_ok() })
            })
        };
        let first = start(p.clone());
        h.settle();
        let buf = h.update(|cx| reviews(cx.editor())[0]);
        let second = start(p);
        h.settle();
        assert_eq!(h.update(|cx| reviews(cx.editor()).len()), 2);

        drop(first);
        h.settle();
        h.update(|cx| {
            let ed = cx.editor();
            assert!(ed.buffers.get(buf).is_none());
            assert_eq!(reviews(ed).len(), 1);
        });
        drop(second);
        h.settle();
        assert!(h.update(|cx| reviews(cx.editor()).is_empty()));
        assert_eq!(h.fixture().read("code.txt").as_deref(), Some("before\n"));
    }

    #[test]
    fn a_finish_before_withdrawal_cannot_write_to_a_closed_request() {
        let mut h = editor();
        let mut p = proposal(&h);
        p.writes = true;
        h.run("review", move |core| async move { review(&core, p).await });
        let (buf, _original) = h.update(|cx| {
            let ed = cx.editor();
            let buf = keep_first(ed);
            let review = buffer::state_mut(ed, buf).expect("proposal");
            let Subject::Proposal(p) = &mut review.subject else {
                panic!("proposal")
            };
            // Keep the original sender alive so withdrawal cannot run before finish.
            let original = p.reply.replace(oneshot::channel().0).expect("open request");
            (buf, original)
        });
        let result = h.run("finish", move |core| async move { finish(&core, buf).await });
        assert!(matches!(result, Some(Err(CmdError::Cancelled))));
        assert_eq!(h.fixture().read("code.txt").as_deref(), Some("before\n"));
    }

    #[test]
    fn an_ended_turn_cannot_start_a_write_while_its_review_is_still_open() {
        let mut h = editor();
        let mut p = proposal(&h);
        p.writes = true;
        let turn = CancelToken::detached();
        let over = turn.child();
        h.run("review", move |core| async move {
            ide_review(&core, p, None, over).await
        });
        let buf = h.update(|cx| keep_first(cx.editor()));
        turn.cancel();
        let result = h.run("finish", move |core| async move { finish(&core, buf).await });
        assert!(matches!(result, Some(Err(CmdError::Cancelled))));
        assert_eq!(h.fixture().read("code.txt").as_deref(), Some("before\n"));
    }

    #[test]
    fn killing_a_review_during_the_write_does_not_answer_the_caller() {
        let mut h = editor();
        let p = proposal(&h);
        let got = Rc::new(std::cell::RefCell::new(None));
        let result = Rc::clone(&got);
        h.run("review", move |core| async move {
            let answer = review(&core, p).await.expect("review");
            *result.borrow_mut() = Some(answer);
        });
        let pending = h.update(|cx| {
            let ed = cx.editor();
            let buf = reviews(ed)[0];
            let pending = take_reply(ed, buf).expect("writer holds reply");
            ed.kill_buffer(buf);
            pending
        });
        h.settle();
        assert_eq!(*got.borrow(), None);
        pending
            .send((unwritten(ProposalOutcome::Accepted), None))
            .expect("waiting");
        h.settle();
        assert_eq!(*got.borrow(), Some(unwritten(ProposalOutcome::Accepted)));
    }

    #[test]
    fn a_partial_or_second_file_in_a_patch_never_opens_a_review() {
        let mut h = editor();
        for patch in [
            "--- f\n+++ f\n@@ -1 +1 @@\n-before\n",
            "--- f\n+++ f\n@@ -1 +1 @@\n-before\n+after\n--- g\n+++ g\n@@ -1 +1 @@\n-a\n+b\n",
            "--- f\n+++ f\n@@ -1 +1 @@\n-a\n+b\ndiff --git g g\n--- g\n+++ g\n@@ -1 +1 @@\n-before\n+after\n",
        ] {
            let params = serde_json::json!({ "path": h.path("code.txt"), "patch": patch });
            let error = h
                .run("propose", move |core| async move {
                    super::super::api::call_as_user(&core, "review.propose", params).await
                })
                .expect("answered without review")
                .expect_err("invalid patch");
            assert_eq!(error.data_kind(), Some("invalid_argument"), "{patch:?}");
            assert!(h.update(|cx| reviews(cx.editor()).is_empty()));
        }
        assert_eq!(h.fixture().read("code.txt").as_deref(), Some("before\n"));
    }

    #[test]
    fn a_patch_reviews_its_original_base_even_after_an_intervening_edit() {
        let mut h = editor();
        let p = proposal(&h);
        let (mut p, base) = h
            .run("base", move |core| async move {
                let base = base_of(&core, &p.target).await.expect("base");
                (p, base)
            })
            .expect("base read");
        h.fixture()
            .write("code.txt", "someone else's work\n")
            .expect("intervening change");
        h.run("patch", move |core| async move {
            let patch = "--- a/code.txt\n+++ b/code.txt\n@@ -1 +1 @@\n-before\n+after\n";
            let text = super::super::api::patched(&core, base.text.clone(), patch.into())
                .await
                .expect("apply patch");
            p.change = ProposalChange::Text(text);
            review_from(&core, p, base, Source::default()).await
        });
        h.update(|cx| {
            let ed = cx.editor();
            let review = buffer::state(ed, reviews(ed)[0]).expect("proposal");
            let Subject::Proposal(p) = &review.subject else {
                panic!("proposal")
            };
            assert_eq!(p.base, Text::from("before\n"));
        });
    }

    #[test]
    fn a_cancelled_or_dropped_refresh_releases_only_its_own_turn() {
        let mut h = editor();
        let p = proposal(&h);
        h.run("review", move |core| async move { review(&core, p).await });
        h.update(|cx| {
            let ed = cx.editor();
            let buf = reviews(ed)[0];
            let generation = buffer::state(ed, buf).expect("review").generation;
            let refresh = buffer::reserve(ed, buf, generation, CancelToken::detached()).expect("refresh");
            assert!(buffer::occupy(ed, buf, generation).is_err());
            refresh.cancel();
            let newer = buffer::reserve(ed, buf, generation, CancelToken::detached()).expect("new refresh");
            drop(refresh);
            assert!(buffer::occupy(ed, buf, generation).is_err());
            drop(newer);
            let write = buffer::occupy(ed, buf, generation).expect("reject");
            assert!(
                buffer::occupy(ed, buf, generation).is_err(),
                "cannot close mid-write"
            );
            drop(write);
            assert!(buffer::occupy(ed, buf, generation).is_ok());
        });
    }
}
