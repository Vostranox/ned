// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The review buffer. Proposals and checkpoint diffs share one `SectionDoc` format built off the core.
//! Proposal decisions take effect on finish. Rejecting a checkpoint hunk restores it immediately.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use futures_util::future::LocalBoxFuture;
use ned_api::methods::buffer::excluded;
use ned_base::{
    BufferId, CallerId, CancelToken, ColumnUnit, FaceId, ItemKey, KeymapId, Merge as _, ModeId, Pos, Prio,
    SessionId, Version, ViewId,
};
use ned_core::buffer::lifecycle::KeepUnsaved;
use ned_core::buffer::provider::{BufferProvider, Refresh};
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::command::StaticPlace;
use ned_core::command::args::{ArgSpec, ArgValue, Args};
use ned_core::command::def::{CmdResult, CommandDef, Handler};
use ned_core::command::invocation::Invocation;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::{ColorRef, FaceSpec, Weight};
use ned_core::files::Quotes;
use ned_core::keymap::describe::KeyNames;
use ned_core::keymap::map;
use ned_core::list::index::{FileRef, Item, ItemKind, LocPos, Target};
use ned_core::list::locations::PreparedLocations;
use ned_core::list::target::{Flash, visit_resolved, visit_target};
use ned_core::list::{
    self, CommitReport, EditPolicy, EditTarget, FieldEdit, FieldSpec, ListBehavior, Visit, provider,
};
use ned_core::mode::{Detect, ModeDef, ModeKind, activate};
use ned_core::prompt::{Asker, ask};
use ned_core::proposal::{ProposalOutcome, ProposalTarget};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::visibility::SECTION_MAP;
use ned_core::section::{SectionDoc, SectionSpec, SectionWriter, render_doc, section_at};
use ned_core::value::{Callback, Value};
use ned_core::view::{DisplayAction, DisplayParams, display_buffer, ops};
use ned_core::{AsyncCx, CmdError, Cx, Editor, ReadCx};
use ned_git::RepoHandle;
use ned_git::checkpoint::{Capture, CheckpointRef};
use ned_git::parse::diff::{DiffSet, FileDiff, FileStatus, Hunk, LineKind};
use ned_git::parse::quoted_path::RepoPath;
use ned_git_ui::sections::HunkPart;
use ned_text::{HistoryPolicy, SelectionSet, Text};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use tokio::sync::oneshot;

use super::decor::{self, Layout, Shown, Tally};
use super::model::{self, Decision, Decisions, Keyed, SideLine, Unit};
use super::{apply, checkpoint, proposal};
use crate::hub;

pub const REVIEW_MODE: &str = "agent-review";

pub const MODE_MAP: &str = "agent-review";

pub(super) fn summary_line(title: &str) -> u32 {
    title.split('\n').count() as u32
}

pub const DECOR_NAMESPACE: &str = "review";

#[derive(Clone, Copy, Debug)]
pub(crate) struct Faces {
    heading: FaceId,
    help: FaceId,
    file: FaceId,
    hunk: FaceId,
    added: FaceId,
    removed: FaceId,
    context: FaceId,
    pub kept: FaceId,
    pub rejected_tag: FaceId,
    pub rejected: FaceId,
}

impl Faces {
    pub(super) fn register(reg: &mut Registrar<'_>) -> Faces {
        let fg = |colour: &str| FaceSpec {
            fg: Some(ColorRef::Palette(Arc::from(colour))),
            ..FaceSpec::default()
        };
        let bold = |spec: FaceSpec| FaceSpec {
            weight: Some(Weight(700)),
            ..spec
        };
        Faces {
            heading: reg.face("review-heading", bold(fg("yellow"))),
            help: reg.face("review-help", fg("bg-strong")),
            file: reg.face("review-file-heading", bold(FaceSpec::default())),
            hunk: reg.face(
                "review-hunk-heading",
                FaceSpec {
                    bg: Some(ColorRef::Palette(Arc::from("bg-alt"))),
                    ..FaceSpec::default()
                },
            ),
            added: reg.face("review-added", fg("green")),
            removed: reg.face("review-removed", fg("red")),
            context: reg.face("review-context", FaceSpec::default()),
            kept: reg.face("review-kept", bold(fg("green"))),
            rejected_tag: reg.face("review-rejected-tag", bold(fg("red"))),
            rejected: reg.face(
                "review-rejected",
                FaceSpec {
                    strike: Some(ColorRef::Palette(Arc::from("bg-strong"))),
                    ..fg("bg-strong")
                },
            ),
        }
    }

    pub(crate) fn of(ed: &Editor) -> Option<Faces> {
        ed.ext.get::<Faces>().copied()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub finished: bool,
    pub kept: usize,
    pub rejected: usize,
    pub pending: usize,
    /// If the tree is unchanged, `review.finish` returns the latest checkpoint again.
    pub reviewed: Option<CheckpointRef>,
}

#[derive(Clone, Copy)]
pub(super) enum ProposalDisplay {
    New,
    /// The predecessor's window and the buffer left there until the render lands.
    Promoted(Option<(ViewId, BufferId)>),
    Shown {
        decide_after: Option<std::time::Instant>,
    },
}

pub(crate) struct ProposalReview {
    pub caller: CallerId,
    pub session: Option<SessionId>,
    pub tab: Option<CancelToken>,
    pub(super) display: ProposalDisplay,
    pub target: ProposalTarget,
    pub reason: Arc<str>,
    pub who: Option<Arc<str>>,
    pub name: Arc<str>,
    pub path: Option<PathBuf>,
    /// Private files quoted in the review.
    pub quotes: Vec<PathBuf>,
    /// The buffer and version the proposal was based on.
    pub buffer: Option<(BufferId, Version)>,
    /// A file opened during review still requires the exact bytes reviewed, even on retry.
    pub(super) disk_base: Option<ned_core::files::save::DiskVersion>,
    pub base: Text,
    pub original: Text,
    /// The proposed text including committed list edits.
    pub proposed: Text,
    pub new_file: bool,
    /// False for `openDiff`, where Claude writes the file.
    pub writes: bool,
    /// A failed save leaves the committed revision and its original verdict intact.
    pub(super) applied: Option<(apply::Revision, ProposalOutcome)>,
    pub(super) reply: Option<proposal::Reply>,
}

impl ProposalReview {
    fn directory(&self) -> PathBuf {
        self.path
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .unwrap_or_default()
    }
}

#[derive(Clone, Default)]
pub(super) struct Snapshot {
    turn: Option<hub::ReviewTurn>,
    pub(super) commit: Arc<str>,
    pub(super) tree: Arc<str>,
    pub(super) visits: Arc<FxHashMap<BufferId, (Version, Text)>>,
}

pub(crate) struct CheckpointReview {
    pub repo: RepoHandle,
    pub(super) snapshot: Snapshot,
    pub at: CheckpointRef,
    pub base: String,
    pub session: Option<SessionId>,
    pub who: Arc<str>,
    pub reply: Option<oneshot::Sender<Summary>>,
}

pub(crate) enum Subject {
    Proposal(Box<ProposalReview>),
    Checkpoint(CheckpointReview),
}

pub(crate) struct ReviewState {
    reading: Option<&'static str>,
    read_guard: Option<StopRead>,
    pub subject: Subject,
    pub(super) title: String,
    pub keyed: Arc<Keyed>,
    /// Identifies the diff that produced each item. Replacing the diff increments the generation.
    /// Appending streamed files leaves earlier items valid.
    pub generation: u64,
    /// A cancelled refresh can leave the previous list on screen.
    displayed: Option<u64>,
    pub decisions: Decisions,
    /// Saved edits to check against the next checkpoint diff.
    pub(super) edited: Arc<Vec<EditedSide>>,
    /// The exact inverse of each rejection made in a file buffer.
    pub(super) restored: FxHashMap<model::UnitKey, apply::Restored>,
    /// Checkpoint changes already applied whose saves failed, keyed by the original file.
    pub(super) unsaved: FxHashMap<PathBuf, apply::PendingSave>,
    /// Dropping the running future releases the only strong reference.
    busy: std::rc::Weak<CancelToken>,
    rejecting: std::rc::Weak<FxHashSet<Unit>>,
    pub shown: Shown,
}

impl ReviewState {
    fn is_busy(&self) -> bool {
        self.busy.upgrade().is_some_and(|turn| !turn.is_cancelled())
    }

    fn new(subject: Subject, keyed: Keyed) -> ReviewState {
        let shown = Shown::new(Tally::of(&keyed, &Decisions::default()));
        ReviewState {
            subject,
            title: String::new(),
            reading: None,
            read_guard: None,
            keyed: Arc::new(keyed),
            generation: 0,
            displayed: None,
            decisions: Decisions::default(),
            edited: Arc::default(),
            restored: FxHashMap::default(),
            unsaved: FxHashMap::default(),
            busy: std::rc::Weak::new(),
            rejecting: std::rc::Weak::new(),
            shown,
        }
    }

    fn is_checkpoint(&self) -> bool {
        matches!(self.subject, Subject::Checkpoint(_))
    }

    fn accepts_decisions(&self) -> bool {
        // During the initial read only individual, already visible rows can be picked.
        self.reading.is_some() || self.displayed == Some(self.generation)
    }

    pub(super) fn applied(&self) -> bool {
        matches!(&self.subject, Subject::Proposal(p) if p.applied.is_some())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnitRef {
    pub generation: u64,
    /// A file's heading stands for every unit of the file.
    pub unit: Unit,
}

pub(crate) fn state(ed: &Editor, buf: BufferId) -> Option<&ReviewState> {
    ed.buffers.get(buf)?.ext.get::<ReviewState>()
}

pub(crate) fn state_mut(ed: &mut Editor, buf: BufferId) -> Option<&mut ReviewState> {
    ed.buffers.get_mut(buf)?.ext.get_mut::<ReviewState>()
}

/// Count each decision, including a rename or executable bit alongside the text.
pub fn counts(ed: &Editor, buf: BufferId) -> Option<model::Counts> {
    Some(state(ed, buf)?.shown.tally.all())
}

/// A checkpoint decision can still be updating a buffer or saving it between Git jobs.
pub fn checkpoints_idle(ed: &Editor) -> bool {
    ed.buffers.iter().all(|(_, buffer)| {
        buffer
            .ext
            .get::<ReviewState>()
            .is_none_or(|review| !review.is_checkpoint() || !review.is_busy())
    })
}

pub(crate) fn not_a_review() -> CmdError {
    CmdError::user("Not a review buffer")
}

fn is_checkpoint(core: &AsyncCx, buf: BufferId) -> Result<bool, CmdError> {
    core.read(|r| state(r.editor(), buf).map(ReviewState::is_checkpoint))?
        .ok_or_else(not_a_review)
}

struct View {
    reading: Option<(&'static str, String)>,
    title: String,
    keyed: Arc<Keyed>,
    generation: u64,
    root: PathBuf,
    target: Option<BufferId>,
    source_side: model::Side,
    faces: Faces,
}

pub async fn review_checkpoint(
    core: &AsyncCx,
    session: SessionId,
    at: CheckpointRef,
) -> Result<BufferId, CmdError> {
    let repo = checkpoint::repo_of_session(core, session, &at).await?;
    let (buf, _) = open_checkpoint(core, repo, at, Some(session), Opening::default()).await?;
    Ok(buf)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opening {
    /// Without focus, the review opens beside the selected window.
    pub focus: bool,
    pub wait: bool,
}

impl Default for Opening {
    fn default() -> Self {
        Opening {
            focus: true,
            wait: false,
        }
    }
}

/// With `how.wait`, an abort during the read can still return a summary.
pub async fn open_checkpoint(
    core: &AsyncCx,
    repo: RepoHandle,
    at: CheckpointRef,
    session: Option<SessionId>,
    how: Opening,
) -> Result<(BufferId, Option<oneshot::Receiver<Summary>>), CmdError> {
    let checkpoints = repo.checkpoints();
    let who = core.read(|r| {
        session.and_then(|s| hub::name_of(r.editor(), s)).map_or_else(
            || Arc::from(format!("{}/{}", at.session_label(), at.n)),
            Arc::from,
        )
    })?;
    let (reply, summary) = if how.wait {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let dir = repo.paths().worktree.clone();
    let name = format!("review: {who}");
    let subject = Subject::Checkpoint(CheckpointReview {
        repo: repo.clone(),
        snapshot: Snapshot::default(),
        at: at.clone(),
        base: format!("checkpoint {}", at.n),
        session,
        who,
        reply,
    });
    let cancel = CancelToken::detached();
    let mut review = ReviewState::new(subject, Keyed::default());
    review.reading = Some("Taking worktree snapshot");
    review.read_guard = Some(StopRead(cancel.clone()));
    let _command_guard = StopRead(cancel.clone());
    let buf = create(core, &name, dir, review)?;
    shown_or_killed(core, buf, how.focus).await?;
    core.update(|cx| {
        ned_core::redisplay::modeline::set_running_process(
            cx.editor(),
            buf,
            vec![ned_core::redisplay::modeline::Span::new("Review", &[])],
        )
    })?;
    let title_core = core.clone();
    let title_at = at.clone();
    core.spawn(
        ned_core::runtime::TaskScope::Detached,
        "review.title",
        async move {
            if let Ok(base) = checkpoint_title(&title_core, &checkpoints, &title_at).await {
                let redraw = title_core.update(|cx| {
                    let review = state_mut(cx.editor(), buf)?;
                    let Subject::Checkpoint(c) = &mut review.subject else {
                        return None;
                    };
                    c.base = base;
                    Some(review.reading.is_none())
                });
                if matches!(redraw, Ok(Some(true))) {
                    let _ = render(&title_core, buf).await;
                }
            }
        },
    );
    // The reader owns its cleanup even if the invoking command is quit.
    let (done, answer) = oneshot::channel();
    let worker = core.clone();
    let token = cancel.clone();
    core.spawn(
        ned_core::runtime::TaskScope::Detached,
        "review.read",
        async move {
            let read = read_checkpoint(&worker, buf, &repo, &at, &token);
            let result = match ned_core::command::args::cancellable(&token, read)
                .await
                .and_then(|r| r)
            {
                // Closing the buffer mid-read may surface as a missing buffer error.
                Err(_) if token.is_cancelled() => Err(CmdError::Cancelled),
                result => result,
            };
            if result.is_err() {
                let _ = worker.update(|cx| cx.editor().kill_buffer(buf));
            }
            let _ = done.send(result);
        },
    );
    match answer.await.map_err(|_| CmdError::Cancelled)? {
        Ok(()) => {}
        // An abort sends the summary. Killing the buffer closes the channel.
        Err(CmdError::Cancelled) if how.wait => {}
        Err(err) => return Err(err),
    }
    if !how.wait && !core.read(|r| state(r.editor(), buf).is_some())? {
        return Err(CmdError::Cancelled);
    }
    Ok((buf, summary))
}

/// The command and buffer each hold a guard so dropping either stops the read.
struct StopRead(CancelToken);

impl Drop for StopRead {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Both opening and refreshing need whole file sections. A cut hunk cannot be reversed safely.
async fn checkpoint_stream(
    core: &AsyncCx,
    buf: BufferId,
    repo: &RepoHandle,
    at: &CheckpointRef,
    cancel: &CancelToken,
) -> Result<
    (
        Snapshot,
        ned_git::repo::StreamHandle,
        ned_base::BatchReader<DiffSet>,
    ),
    CmdError,
> {
    let (turn, visits) = core
        .read(|r| {
            let ed = r.editor();
            let Subject::Checkpoint(c) = &state(ed, buf)?.subject else {
                return None;
            };
            let turn = c.session.and_then(|id| hub::review_turn(ed, id));
            let root = &repo.paths().worktree;
            let visits = ed
                .buffers
                .iter()
                .filter_map(|(id, b)| {
                    let file = b.file.as_ref()?;
                    if !file.path.starts_with(root)
                        && !file.canonical.as_ref().is_some_and(|p| p.starts_with(root))
                    {
                        return None;
                    }
                    Some((id, apply::saved_text(ed, id)?))
                })
                .collect();
            Some((turn, Arc::new(visits)))
        })?
        .ok_or_else(not_a_review)?;
    let (query, commit, tree) = repo
        .checkpoints()
        .snapshot_diff(at, &[], cancel.clone())
        .await
        .map_err(checkpoint::git_error)?;
    let (sink, files) = ned_base::batch_reader(ned_base::BatchLimits::BYTES);
    Ok((
        Snapshot {
            turn,
            commit,
            tree,
            visits,
        },
        repo.stream(query, sink, cancel.clone()),
        files,
    ))
}

async fn read_checkpoint(
    core: &AsyncCx,
    buf: BufferId,
    repo: &RepoHandle,
    at: &CheckpointRef,
    cancel: &CancelToken,
) -> CmdResult {
    let (snapshot, stream, mut files) = checkpoint_stream(core, buf, repo, at, cancel).await?;
    core.update(|cx| {
        if let Some(review) = state_mut(cx.editor(), buf)
            && let Subject::Checkpoint(c) = &mut review.subject
        {
            c.snapshot = snapshot;
            review.reading = Some("Reading changes");
        }
    })?;
    render(core, buf).await?;
    while let Some(batch) = files.recv().await {
        let batch = keyed(core, batch).await?;
        let first = core.update(|cx| {
            let review = state_mut(cx.editor(), buf).ok_or(CmdError::Cancelled)?;
            let first = review.keyed.diff.is_empty();
            review.shown.tally.append_pending(&batch);
            let private = private_files(&batch.diff, &repo.paths().worktree);
            Arc::make_mut(&mut review.keyed).append(batch);
            review.displayed = None;
            note_quotes(cx.editor(), buf, private);
            Ok::<_, CmdError>(first)
        })??;
        render(core, buf).await?;
        if first {
            core.update(|cx| {
                let ed = cx.editor();
                if let Some(view) = ed.view_showing(buf)
                    && ed.views.get(view).is_some_and(|v| v.sels.primary().head == 0)
                {
                    first_unit(ed, buf, view);
                }
            })?;
        }
    }
    stream.finished().await.map_err(checkpoint::git_error)?;
    core.update(|cx| {
        if let Some(s) = state_mut(cx.editor(), buf) {
            s.reading = None;
        }
        ned_core::redisplay::modeline::set_process(cx.editor(), buf, Vec::new());
    })?;
    render(core, buf).await
}

async fn checkpoint_title(
    core: &AsyncCx,
    checkpoints: &ned_git::checkpoint::Checkpoints,
    at: &CheckpointRef,
) -> Result<String, CmdError> {
    let listed = checkpoints
        .list(Some(&at.session))
        .await
        .map_err(checkpoint::git_error)?
        .into_iter()
        .find(|c| &c.at == at);
    Ok(match listed {
        Some(listed) => {
            // The first local time lookup may read the time zone from disk.
            let when = core
                .services()
                .cpu
                .run(Prio::Io, CancelToken::detached(), move |_| {
                    ned_platform::time::local_time_of_day(listed.created)
                })
                .await
                .ok()
                .flatten()
                .map(|(h, m, s)| format!("{h:02}:{m:02}:{s:02}, "))
                .unwrap_or_default();
            format!("checkpoint {} ({when}\"{}\")", at.n, listed.label)
        }
        None => format!("checkpoint {}", at.n),
    })
}

pub(super) fn create_proposal(
    core: &AsyncCx,
    review: ProposalReview,
    keyed: Keyed,
) -> Result<BufferId, CmdError> {
    let name = match &review.who {
        Some(who) => format!("proposal: {} ({who})", review.name),
        None => format!("proposal: {}", review.name),
    };
    let dir = review.directory();
    create(
        core,
        &name,
        dir,
        ReviewState::new(Subject::Proposal(Box::new(review)), keyed),
    )
}

/// A ready successor takes the outgoing window immediately. A slow one can reclaim
/// the window only while it still shows the buffer chosen by the kill.
pub(super) fn dismiss_proposal(cx: &mut Cx<'_>, old: BufferId, next: Option<BufferId>) {
    let ed = cx.editor();
    let Some(next) = next else {
        ed.kill_buffer(old);
        return;
    };
    let view = ed.view_showing(old);
    let inherited = match state(ed, old).map(|s| &s.subject) {
        Some(Subject::Proposal(p)) => match p.display {
            ProposalDisplay::Promoted(window) => window,
            _ => None,
        },
        _ => None,
    };
    let ready = state(ed, next).is_some_and(ReviewState::accepts_decisions);
    if !ready {
        ed.kill_buffer(old);
    }
    let window = view
        .and_then(|v| Some((v, ed.views.get(v)?.buffer)))
        .or(inherited);
    if let Some(Subject::Proposal(p)) = state_mut(ed, next).map(|s| &mut s.subject) {
        p.display = ProposalDisplay::Promoted(window);
    }
    if ready {
        if let Err(err) = show_proposal(cx, next) {
            cx.editor().report_error("review", &err);
        }
        cx.editor().kill_buffer(old);
    }
}

/// Rendering and promotion can finish in either order. Only a ready queue head takes a window.
pub(super) fn show_proposal(cx: &mut Cx<'_>, buf: BufferId) -> CmdResult {
    let ed = cx.editor();
    let review = state(ed, buf).ok_or(CmdError::Cancelled)?;
    let Subject::Proposal(p) = &review.subject else {
        return Err(not_a_review());
    };
    if !review.accepts_decisions() || p.tab.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Ok(());
    }
    let link = p.session.and_then(|id| hub::acp_ref(ed, id));
    if link.is_some_and(|link| link.reviews.first().is_none_or(|head| head.buffer != buf)) {
        return Ok(());
    }
    let queued = link.is_some();
    let (promoted, window) = match p.display {
        ProposalDisplay::New => (false, None),
        ProposalDisplay::Promoted(window) => (true, window),
        ProposalDisplay::Shown { .. } => return Ok(()),
    };
    let replacement =
        window.and_then(|(view, expected)| (ed.views.get(view)?.buffer == expected).then_some(view));
    if let Some(view) = replacement.and_then(|view| ops::show(ed, view, buf).ok()) {
        first_unit(ed, buf, view);
    } else {
        if window.is_none() {
            if queued {
                display_proposal(cx, buf)?;
            } else {
                display_review(cx, buf, false)?;
            }
        }
        let ed = cx.editor();
        if let Some(b) = ed.buffers.get(buf) {
            ed.message_literal(format!("A proposal waits for review in {}", b.name()));
        }
    }
    let decide_after = promoted.then(|| cx.services().clock.now() + ned_core::prompt::choice::REST);
    if let Some(Subject::Proposal(p)) = state_mut(cx.editor(), buf).map(|s| &mut s.subject) {
        p.display = ProposalDisplay::Shown { decide_after };
    }
    Ok(())
}

fn display_proposal(cx: &mut Cx<'_>, buf: BufferId) -> CmdResult {
    let ed = cx.editor();
    let reviews: Vec<_> = ed
        .focused_frame()
        .and_then(|f| ed.frames.get(f)?.tab())
        .into_iter()
        .flat_map(|tab| tab.windows())
        .filter(|&v| {
            ed.views
                .get(v)
                .is_some_and(|v| v.buffer != buf && state(ed, v.buffer).is_some())
        })
        .collect();
    match reviews.as_slice() {
        [] => display_review(cx, buf, false),
        [other] => {
            if let Some(view) = ned_core::view::display_unselected(
                cx,
                *other,
                buf,
                DisplayAction::Other,
                DisplayParams::PLAIN,
            ) {
                first_unit(cx.editor(), buf, view);
            }
            Ok(())
        }
        // All the reviews stay reachable by name and through agents.next_waiting.
        _ => Ok(()),
    }
}

fn create(core: &AsyncCx, name: &str, dir: PathBuf, review: ReviewState) -> Result<BufferId, CmdError> {
    core.update(|cx| {
        let ed = cx.editor();
        let b = ed.create_buffer(BufferSpec {
            // Typing during a list edit can be undone. Renders record no undo and act as undo barriers.
            history: HistoryPolicy::Record,
            dir,
            ..BufferSpec::new(name, BufferKind::Special).tool("review")
        });
        let (session, prefix, suffix) = match &review.subject {
            Subject::Checkpoint(c) => (c.session, "review: ".to_owned(), ""),
            Subject::Proposal(p) => (p.session, format!("proposal: {} (", p.name), ")"),
        };
        let owner = session.and_then(|id| hub::surface_of(ed, id)?.buffer());
        if let Subject::Proposal(p) = &review.subject {
            note_quotes(ed, b, p.quotes.clone());
        }
        if let Some(buffer) = ed.buffers.get_mut(b) {
            if matches!(&review.subject, Subject::Proposal(_)) {
                buffer.ext.insert(KeepUnsaved(proposal::recover));
            }
            if let Some(owner) = owner {
                buffer.ext.insert(ned_core::buffer::name::Related {
                    owner,
                    prefix,
                    suffix,
                });
            }
            buffer.provider = Some(Rc::new(ReviewProvider));
            buffer.items.behavior = Some(Rc::new(ReviewBehavior { buf: b }));
            buffer.ext.insert(review);
        }
        let mode = ned_core::mode::named(ed, REVIEW_MODE).ok_or_else(|| CmdError::user("No review mode"))?;
        activate::set_major(cx, b, mode)?;
        Ok::<_, CmdError>(b)
    })?
}

/// A rename can expose private text under either name.
pub(super) fn paths(file: &FileDiff) -> impl Iterator<Item = &RepoPath> {
    file.orig.iter().chain([&file.path])
}

fn private_files(diff: &DiffSet, root: &Path) -> Vec<PathBuf> {
    diff.files
        .iter()
        .flat_map(paths)
        .map(|path| path.under(root))
        .filter(|path| excluded(path))
        .collect()
}

/// Agents cannot read a review that quotes a private file.
fn note_quotes(ed: &mut Editor, buf: BufferId, files: Vec<PathBuf>) {
    if files.is_empty() {
        return;
    }
    if let Some(buffer) = ed.buffers.get_mut(buf) {
        let quotes = &mut buffer.ext.get_or_default::<Quotes>().0;
        quotes.extend(files);
        quotes.sort_unstable();
        quotes.dedup();
    }
}

/// Prevent decisions after the caller has been told the review failed to open.
async fn shown_or_killed(core: &AsyncCx, buf: BufferId, select: bool) -> CmdResult {
    let shown = show(core, buf, select).await;
    if shown.is_err() {
        let _ = core.update(|cx| cx.editor().kill_buffer(buf));
    }
    shown
}

async fn show(core: &AsyncCx, buf: BufferId, select: bool) -> CmdResult {
    render(core, buf).await?;
    core.update(|cx| display_review(cx, buf, select))?
}

fn display_review(cx: &mut Cx<'_>, buf: BufferId, select: bool) -> CmdResult {
    let (action, params) = if select {
        (
            DisplayAction::Same,
            DisplayParams {
                select: true,
                ..DisplayParams::PLAIN
            },
        )
    } else {
        (DisplayAction::Other, DisplayParams::PLAIN)
    };
    let view = display_buffer(cx, buf, action, params)
        .ok_or_else(|| CmdError::user("No window to show the review in"))?;
    first_unit(cx.editor(), buf, view);
    Ok(())
}

fn first_unit(ed: &mut Editor, buf: BufferId, view: ned_base::ViewId) {
    let first = ed.buffers.get(buf).and_then(|b| {
        let key = b.items.first(|_, item| unit_ref(item).is_some())?;
        b.items.range(key)
    });
    if let (Some(range), Some(v)) = (first, ed.views.get_mut(view)) {
        v.sels = SelectionSet::new(range.start);
    }
}

pub(crate) fn unit_ref(item: &Item) -> Option<UnitRef> {
    item.payload.as_ref()?.downcast_ref::<UnitRef>().copied()
}

pub(crate) async fn keyed(core: &AsyncCx, diff: DiffSet) -> Result<Keyed, CmdError> {
    Ok(core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            Keyed::new(diff)
        })
        .await?)
}

pub(crate) async fn render(core: &AsyncCx, buf: BufferId) -> CmdResult {
    provider::run(core, buf, |generation| render_as(core, buf, Some(generation))).await
}

async fn render_as(core: &AsyncCx, buf: BufferId, generation: Option<ned_base::Generation>) -> CmdResult {
    let view = Arc::new(core.read(|r| view(r, core, buf))?.ok_or_else(not_a_review)?);
    // A stale render may be retried. Only the last layout matches the buffer.
    let placed = Arc::new(Mutex::new(None));
    let put = Arc::clone(&placed);
    let title = view.title.clone();
    let displayed = view.generation;
    let stop = view.reading.as_ref().map(|(_, stop)| stop.clone());
    let line = summary_line(&view.title) + 1;
    render_doc(core, buf, generation, move |vis| {
        let doc = SectionDoc::build_with(vis, |w| write(&view, w));
        if let Ok(mut slot) = put.lock() {
            let locations = view.target.map(|_| PreparedLocations::new(doc.items()));
            *slot = Some((Layout::of_doc(&doc, view.generation), locations));
        }
        doc
    })
    .await?;
    let (layout, locations) = placed.lock().ok().and_then(|mut slot| slot.take()).unzip();
    core.update(|cx| {
        if let Some(review) = state_mut(cx.editor(), buf) {
            review.displayed = Some(displayed);
            review.title = title;
            // Only kept hunks land in the buffer. Follow the actual commits from the old side,
            // including when the first visit comes after a failed save.
            if let Subject::Proposal(p) = &review.subject
                && let Some((id, version)) = p.buffer
                && let Some(mut places) = locations.flatten()
            {
                places.searched(|_| Some((id, version, p.base.clone())));
                if let Some(list) = cx.editor().buffers.get_mut(buf) {
                    PreparedLocations::install(list, true, Some(places));
                }
            }
        }
        refresh_title(cx, buf);
        decor::rendered(cx, buf, layout);
        ned_core::keymap::header::watch(cx.editor(), buf, line, READING_HEADER, stop);
    })?;
    Ok(())
}

fn heading(ed: &Editor, buf: BufferId, review: &ReviewState) -> (String, PathBuf, Option<BufferId>) {
    let owner = ed
        .buffers
        .get(buf)
        .and_then(|b| b.ext.get::<ned_core::buffer::name::Related>())
        .and_then(|title| ed.buffers.get(title.owner))
        .map(|b| &**b.name());
    match &review.subject {
        Subject::Proposal(p) => {
            let from = owner
                .or(p.who.as_deref())
                .map(|w| format!("  from {w}"))
                .unwrap_or_default();
            // Show the full path so the user can verify the target before accepting.
            let place = p
                .path
                .as_deref()
                .map(|p| format!("  {}", p.display()))
                .unwrap_or_default();
            let title = format!("Proposal  {}{from}  ({}){place}", p.name, p.reason);
            (title, p.directory(), p.buffer.map(|(b, _)| b))
        }
        Subject::Checkpoint(c) => {
            let title = format!(
                "Review  {}   base: {}  →  working tree",
                owner.unwrap_or(&c.who),
                c.base
            );
            (title, c.repo.paths().worktree.clone(), None)
        }
    }
}

/// Defer title changes while an edit session relies on the text around its fields.
fn refresh_title(cx: &mut Cx<'_>, buf: BufferId) {
    let ed = cx.editor();
    if list::editable::is_editing(ed, buf) {
        return;
    }
    ed.flush(buf);
    let Some(review) = state(ed, buf) else { return };
    let (title, _, _) = heading(ed, buf, review);
    if review.title.is_empty() || title == review.title {
        return;
    }
    let range = 0..review.title.len();
    if !ed.buffers.get(buf).is_some_and(|b| {
        b.text().len() >= range.end && b.text().slice(range.clone()).to_cow() == review.title
    }) {
        return;
    }
    use ned_core::edit::{Caps, Origin};
    let result = cx
        .edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(range, &title));
    if result.is_ok()
        && let Some(review) = state_mut(cx.editor(), buf)
    {
        review.title = title;
    }
}

fn renamed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(owner) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let reviews: Vec<_> = cx
        .editor()
        .buffers
        .iter()
        .filter_map(|(id, b)| {
            let related = b.ext.get::<ned_core::buffer::name::Related>()?;
            (related.owner == owner && b.ext.get::<ReviewState>().is_some()).then_some(id)
        })
        .collect();
    for buf in reviews {
        refresh_title(cx, buf);
    }
    Ok(Value::Nil)
}

/// Use a live view so key names respect Lua conditions.
fn key_names<'e>(r: &'e ReadCx<'_>, core: &'e AsyncCx, buf: BufferId, view: Option<ViewId>) -> KeyNames<'e> {
    let ed = r.editor();
    view.filter(|&v| ed.views.get(v).is_some_and(|v| v.buffer == buf))
        .or_else(|| ed.view_showing(buf))
        .map_or_else(|| KeyNames::new(ed, buf), |view| KeyNames::live(r, core, view))
}

fn view(r: &ReadCx<'_>, core: &AsyncCx, buf: BufferId) -> Option<View> {
    let ed = r.editor();
    let faces = Faces::of(ed)?;
    let review = state(ed, buf)?;
    let (title, root, target) = heading(ed, buf, review);
    let reading = review.reading.map(|phase| {
        let stop = key_names(r, core, buf, None)
            .substitute(READING_HEADER)
            .into_owned();
        (phase, stop)
    });
    Some(View {
        reading,
        title,
        keyed: Arc::clone(&review.keyed),
        generation: review.generation,
        root,
        target,
        source_side: if review.is_checkpoint() {
            model::Side::New
        } else {
            model::Side::Old
        },
        faces,
    })
}

const READING_HEADER: &str = r"\[review.abort] stop";

fn write(view: &View, w: &mut SectionWriter) {
    let faces = view.faces;
    let diff = &view.keyed.diff;
    w.line(&view.title, Some(faces.heading));
    // The counts follow as a decoration (see `super::decor`), so a decision changes no text.
    if let Some((phase, stop)) = &view.reading {
        w.line(&format!("{phase}…"), None);
        w.line(stop, Some(faces.help));
    } else {
        let hunks: usize = diff.files.iter().map(|f| f.hunks.len()).sum();
        let mut summary = format!(
            "{}, {}:",
            counted(diff.files.len(), "file"),
            counted(hunks, "hunk")
        );
        if diff.truncated {
            summary.push_str(" (the diff was cut: it is too large)");
        }
        w.line(&summary, None);
    }
    w.line("", None);
    if diff.is_empty() && !diff.truncated && view.reading.is_none() {
        w.line("No change.", None);
    }
    for (index, file) in diff.files.iter().enumerate() {
        write_file(view, w, index, file);
    }
}

fn counted(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

fn write_file(view: &View, w: &mut SectionWriter, index: usize, file: &FileDiff) {
    let faces = view.faces;
    let (added, removed) = model::line_counts(file);
    let name = match (&file.orig, file.status) {
        (Some(orig), FileStatus::Renamed | FileStatus::Copied) => format!("{orig} -> {}", file.path),
        _ => file.path.to_string(),
    };
    let mode = match (file.old_mode, file.new_mode) {
        (Some(0o100644), Some(0o100755)) => "  now executable",
        (Some(0o100755), Some(0o100644)) => "  no longer executable",
        _ => "",
    };
    let heading = format!("{:<10} {name} (+{added} −{removed}){mode}", file.status.label());
    let item = unit_item(
        view,
        Unit {
            file: index,
            part: None,
        },
        file_target(view, file, None),
    );
    let spec = SectionSpec::new("file", &file.path.to_string()).item(item);
    w.section_with(spec, |w| {
        w.heading(&heading, Some(faces.file));
        if file.hunks.is_empty() && (mode.is_empty() || file.binary) {
            let what = match file.status {
                _ if file.binary => "Binary file",
                FileStatus::New => "An empty file",
                _ => "No change of the text",
            };
            w.line(what, Some(faces.context));
        }
        for (h, hunk) in file.hunks.iter().enumerate() {
            let header = String::from_utf8_lossy(file.hunk_header(hunk))
                .trim_end()
                .to_owned();
            let unit = Unit::hunk(index, h);
            let item = unit_item(view, unit, file_target(view, file, Some(hunk)));
            w.section_with(SectionSpec::new("hunk", &header).item(item), |w| {
                w.heading(&header, Some(faces.hunk));
                for body in file.hunk_lines(hunk) {
                    let face = match body.kind {
                        LineKind::Added => faces.added,
                        LineKind::Removed => faces.removed,
                        LineKind::Context | LineKind::NoNewline => faces.context,
                    };
                    w.line(&String::from_utf8_lossy(body.text), Some(face));
                }
            });
        }
    });
}

fn unit_item(view: &View, unit: Unit, target: Target) -> Item {
    Item::new(ItemKind::Section { depth: 0 })
        .with_payload(Arc::new(UnitRef {
            generation: view.generation,
            unit,
        }))
        .with_target(target)
}

fn file_target(view: &View, file: &FileDiff, hunk: Option<&Hunk>) -> Target {
    let file = match view.target {
        Some(b) if hunk.is_none() => return Target::Buffer(b),
        Some(b) => FileRef::Buffer(b),
        None => FileRef::Path(file.path.under(&view.root)),
    };
    let line = hunk.map_or(1, |h| {
        let range = match view.source_side {
            model::Side::Old => h.old,
            model::Side::New => h.new,
        };
        model::first_line(range) + 1
    });
    Target::Location {
        file,
        at: LocPos::LineCol {
            line,
            col: 0,
            unit: ColumnUnit::Byte,
        },
        end: None,
    }
}

pub(super) fn check_decision(cx: &mut Cx<'_>, buf: BufferId) -> CmdResult {
    let now = cx.services().clock.now();
    let review = state(cx.editor(), buf).ok_or_else(not_a_review)?;
    if let Subject::Proposal(p) = &review.subject {
        match p.display {
            ProposalDisplay::Promoted(_) => return Err(busy()),
            ProposalDisplay::Shown {
                decide_after: Some(after),
            } if now < after => {
                let name = crate::acp::buffer::shown(&p.name);
                return Err(CmdError::UserLiteral(format!("New proposal: {name}").into()));
            }
            _ => {}
        }
    }
    Ok(())
}

fn picked(cx: &mut Cx<'_>, inv: &Invocation, all: bool) -> Result<(u64, Vec<Unit>), CmdError> {
    let buf = inv.buffer;
    check_decision(cx, buf)?;
    let ed = cx.editor();
    ed.flush(buf);
    let review = state(ed, buf).ok_or_else(not_a_review)?;
    if !review.accepts_decisions() {
        return Err(changed_meanwhile());
    }
    if list::editable::is_editing(ed, buf) || (!review.is_checkpoint() && review.is_busy()) {
        return Err(busy());
    }
    if review.applied() {
        return Err(CmdError::user(proposal::APPLIED));
    }
    if all {
        if review.reading.is_some() {
            return Err(busy());
        }
        return Ok((review.generation, review.keyed.units().to_vec()));
    }
    let head = ed
        .views
        .get(inv.view)
        .map(|v| v.sels.primary().head)
        .ok_or_else(|| CmdError::user("No window"))?;
    let at = section_at(ed, buf, head)
        .and_then(|(key, _)| ed.buffers.get(buf)?.items.get(key))
        .and_then(unit_ref)
        .ok_or_else(|| CmdError::user("No hunk here"))?;
    let units = match at.unit.part {
        Some(_) => vec![at.unit],
        None => review
            .keyed
            .units()
            .iter()
            .copied()
            .filter(|u| u.file == at.unit.file)
            .collect(),
    };
    Ok((at.generation, units))
}

fn filtered(ed: &Editor, buf: BufferId, units: &[Unit], keep: impl Fn(Decision) -> bool) -> Vec<Unit> {
    state(ed, buf).map_or_else(Vec::new, |review| {
        units
            .iter()
            .copied()
            .filter(|u| keep(review.decisions.of(&review.keyed, *u)))
            .collect()
    })
}

pub(crate) fn occupy(ed: &mut Editor, buf: BufferId, generation: u64) -> Result<Rc<CancelToken>, CmdError> {
    if state(ed, buf).is_some_and(|review| !review.accepts_decisions()) {
        return Err(changed_meanwhile());
    }
    if list::editable::is_editing(ed, buf) {
        return Err(busy());
    }
    reserve(ed, buf, generation, CancelToken::never())
}

pub(super) fn reserve(
    ed: &mut Editor,
    buf: BufferId,
    generation: u64,
    cancel: CancelToken,
) -> Result<Rc<CancelToken>, CmdError> {
    let review = state_mut(ed, buf).ok_or_else(not_a_review)?;
    if review.is_busy() {
        return Err(busy());
    }
    if review.generation != generation {
        return Err(changed_meanwhile());
    }
    let turn = Rc::new(cancel);
    review.busy = Rc::downgrade(&turn);
    Ok(turn)
}

fn busy() -> CmdError {
    CmdError::user("The review is still busy with the last change")
}

fn changed_meanwhile() -> CmdError {
    CmdError::user("The review changed meanwhile: look again")
}

pub(super) fn set_decisions(ed: &mut Editor, buf: BufferId, units: &[Unit], decision: Decision) -> Vec<Unit> {
    let Some(review) = state_mut(ed, buf) else {
        return Vec::new();
    };
    let keyed = Arc::clone(&review.keyed);
    let mut changed = Vec::with_capacity(units.len());
    for &unit in units {
        match review.decisions.swap(&keyed, unit, decision) {
            Some(was) if was != decision => {
                if was == Decision::Rejected
                    && let Some(key) = keyed.key(unit)
                {
                    review.restored.remove(&key);
                }
                review.shown.tally.moved(unit, was, decision);
                changed.push(unit);
            }
            _ => {}
        }
    }
    changed
}

/// A refresh can reuse the same unit indices for different changes while a decision is pending.
fn decide(cx: &mut Cx<'_>, buf: BufferId, generation: u64, units: &[Unit], decision: Decision) {
    if state(cx.editor(), buf).is_none_or(|r| r.generation != generation) {
        return;
    }
    let changed = set_decisions(cx.editor(), buf, units, decision);
    decor::decided(cx, buf, &changed);
}

async fn confirm(core: &AsyncCx, inv: &Invocation, question: &str) -> CmdResult {
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(question),
    };
    match ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Bool(true) => Ok(()),
        _ => Err(CmdError::user("Abort")),
    }
}

/// Leave additions of unknown origin pending. Only ask about changes we can reject.
fn rejectable(diff: &DiffSet, units: &mut Vec<Unit>) -> CmdResult {
    let Some(first) = units.first().copied() else {
        return Ok(());
    };
    units.retain(|unit| !diff.files[unit.file].protected);
    if units.is_empty() {
        let path = &diff.files[first.file].path;
        return Err(CmdError::user(format!("{path} cannot be edited here")));
    }
    Ok(())
}

fn question(units: &[Unit]) -> String {
    let (mut hunks, mut renames, mut modes) = (0, 0, 0);
    for unit in units {
        match unit.part {
            Some(HunkPart::Rename) => renames += 1,
            Some(HunkPart::Modes) => modes += 1,
            _ => hunks += 1,
        }
    }
    if renames == 0 && modes == 0 {
        return match hunks {
            1 => "Reject hunk? ".to_owned(),
            n => format!("Reject {n} hunks? "),
        };
    }
    let parts = [(hunks, "hunk"), (renames, "rename"), (modes, "permission change")]
        .into_iter()
        .filter(|&(n, _)| n != 0)
        .map(|(n, what)| counted(n, what))
        .collect::<Vec<_>>();
    format!("Reject {}? ", parts.join(", "))
}

/// A heading can keep a rename or mode change after the text was put back.
/// Keeping a rejected hunk itself still requires undo.
async fn keep(core: AsyncCx, inv: Invocation, all: bool) -> CmdResult {
    let buf = inv.buffer;
    let (generation, units) = core.update(|cx| picked(cx, &inv, all))??;
    let kept = core.update(|cx| {
        let ed = cx.editor();
        let review = state(ed, buf).ok_or_else(not_a_review)?;
        if review.generation != generation {
            return Err(changed_meanwhile());
        }
        let units = if review.is_checkpoint() {
            if let Some(rejecting) = review.rejecting.upgrade()
                && units.iter().any(|u| rejecting.contains(u))
            {
                return Err(busy());
            }
            let open = filtered(ed, buf, &units, |d| d != Decision::Rejected);
            if !all && open.len() < units.len() && !open.iter().any(|u| u.is_metadata()) {
                return Ok(false);
            }
            open
        } else {
            units
        };
        decide(cx, buf, generation, &units, Decision::Kept);
        Ok(true)
    })??;
    if kept {
        return Ok(());
    }
    let message = core.read(|r| {
        key_names(r, &core, buf, Some(inv.view))
            .substitute(KEEP_REJECTED)
            .into_owned()
    })?;
    Err(CmdError::UserLiteral(message.into()))
}

const KEEP_REJECTED: &str = r"A rejected hunk is put back already: \[review.undo] brings it back first";

/// An in-place save also changes the other names. Read their decisions and
/// reserve them in the same update, after the host has answered.
pub(super) async fn reserve_links(
    core: &AsyncCx,
    buf: BufferId,
    todo: &[Unit],
) -> Result<Option<Rc<FxHashSet<Unit>>>, CmdError> {
    let candidates = core.read(|r| {
        let ed = r.editor();
        let review = state(ed, buf)?;
        let Subject::Checkpoint(c) = &review.subject else {
            return None;
        };
        let diff = &review.keyed.diff;
        let root = &c.repo.paths().worktree;
        let names: Vec<_> = diff.files.iter().map(|f| f.path.under(root)).collect();
        // Closed files are replaced by name, even when the mode needs preserving.
        let open: Vec<_> = todo
            .chunk_by(|a, b| a.file == b.file)
            .map(|group| group[0].file)
            .filter(|&i| {
                diff.files[i].status == FileStatus::Modified && ed.buffers.visiting(&names[i]).is_some()
            })
            .collect();
        (names.len() > 1 && !open.is_empty()).then_some((names, open))
    })?;
    let Some((names, open)) = candidates else {
        return Ok(None);
    };
    let stats = core
        .services()
        .vfs
        .lstat_many_checked(names)
        .await
        .map_err(|e| CmdError::user(e.to_string()))?;
    core.update(|cx| {
        let review = state_mut(cx.editor(), buf).ok_or_else(not_a_review)?;
        let reserved = Rc::new(linked_units(
            &review.keyed,
            &review.decisions,
            todo,
            &open,
            &stats,
        )?);
        review.rejecting = Rc::downgrade(&reserved);
        Ok(Some(reserved))
    })?
}

fn linked_units(
    keyed: &Keyed,
    decisions: &Decisions,
    todo: &[Unit],
    open: &[usize],
    stats: &[std::io::Result<ned_platform::fs::Stat>],
) -> Result<FxHashSet<Unit>, CmdError> {
    let linked = |i: usize| {
        let stat = stats.get(i)?.as_ref().ok()?;
        stat.id.filter(|_| stat.nlink > 1)
    };
    let mut reserved = FxHashSet::from_iter(todo.iter().copied());
    for &file in open {
        let Some(id) = linked(file) else { continue };
        for &unit in keyed.units() {
            if unit.file == file || linked(unit.file) != Some(id) || !reserved.insert(unit) {
                continue;
            }
            if keyed.diff.files[unit.file].protected || decisions.of(keyed, unit) == Decision::Kept {
                let path = &keyed.diff.files[file].path;
                return Err(CmdError::user(format!("{path} cannot be edited here")));
            }
        }
    }
    Ok(reserved)
}

async fn reject(core: AsyncCx, inv: Invocation, all: bool) -> CmdResult {
    let buf = inv.buffer;
    let (generation, units) = core.update(|cx| picked(cx, &inv, all))??;
    let mut todo = core.read(|r| {
        filtered(r.editor(), buf, &units, |d| {
            d != Decision::Rejected && !(all && d == Decision::Kept)
        })
    })?;
    if todo.is_empty() {
        if !all && apply::retry_save(&core, buf, generation, &units, model::Side::New).await? {
            return Ok(());
        }
        return Err(CmdError::user("Nothing left to reject here"));
    }
    if !is_checkpoint(&core, buf)? {
        core.update(|cx| decide(cx, buf, generation, &todo, Decision::Rejected))?;
        return Ok(());
    }
    // Other windows can still decide hunks while the question is open.
    let _reservation = core.update(|cx| {
        let ed = cx.editor();
        let turn = occupy(ed, buf, generation)?;
        let review = state_mut(ed, buf).ok_or_else(not_a_review)?;
        rejectable(&review.keyed.diff, &mut todo)?;
        let rejecting = Rc::new(todo.iter().copied().collect());
        review.rejecting = Rc::downgrade(&rejecting);
        Ok::<_, CmdError>((turn, rejecting))
    })??;
    confirm(&core, &inv, &question(&todo)).await?;
    let _links = reserve_links(&core, buf, &todo).await?;
    let done = apply::put(&core, buf, &todo, model::Side::New).await;
    core.update(|cx| decide(cx, buf, generation, &done.units, Decision::Rejected))?;
    done.result
}

async fn undo(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let buf = inv.buffer;
    let (generation, units) = core.update(|cx| picked(cx, &inv, false))??;
    let rejected = core.read(|r| filtered(r.editor(), buf, &units, |d| d == Decision::Rejected))?;
    let mut back = units.clone();
    let mut result = Ok(());
    if rejected.is_empty() && apply::retry_save(&core, buf, generation, &units, model::Side::Old).await? {
        return Ok(());
    }
    if is_checkpoint(&core, buf)? && !rejected.is_empty() {
        let _turn = core.update(|cx| occupy(cx.editor(), buf, generation))??;
        let _links = reserve_links(&core, buf, &rejected).await?;
        let done = apply::put(&core, buf, &rejected, model::Side::Old).await;
        back.retain(|u| !rejected.contains(u) || done.units.contains(u));
        result = done.result;
    }
    core.update(|cx| decide(cx, buf, generation, &back, Decision::Pending))?;
    result
}

async fn finish(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    if is_checkpoint(&core, inv.buffer)? {
        finish_checkpoint(&core, inv.buffer, true).await
    } else {
        proposal::finish(&core, inv.buffer).await
    }
}

async fn abort(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let buf = inv.buffer;
    if is_checkpoint(&core, buf)? {
        return finish_checkpoint(&core, buf, false).await;
    }
    core.update(|cx| {
        check_decision(cx, buf)?;
        let ed = cx.editor();
        // Aborting mid-write could report a rejection after applying the edit.
        if state(ed, buf).is_some_and(ReviewState::is_busy) {
            return Err(busy());
        }
        proposal::abort(cx, buf);
        Ok(())
    })?
}

async fn finish_checkpoint(core: &AsyncCx, buf: BufferId, finished: bool) -> CmdResult {
    if finished && core.read(|r| state(r.editor(), buf).is_some_and(|s| s.reading.is_some()))? {
        return Err(busy());
    }
    let (repo, session, key, counts, generation, turn, base, truncated) = core
        .read(|r| {
            let review = state(r.editor(), buf)?;
            let Subject::Checkpoint(c) = &review.subject else {
                return None;
            };
            let counts = review.shown.tally.all();
            Some((
                c.repo.clone(),
                c.session,
                Arc::clone(&c.at.session),
                counts,
                review.generation,
                c.snapshot.turn,
                Arc::clone(&c.snapshot.commit),
                review.keyed.diff.truncated,
            ))
        })?
        .ok_or_else(not_a_review)?;
    let _turn = core.update(|cx| {
        let ed = cx.editor();
        if finished {
            occupy(ed, buf, generation)
        } else {
            // Ending without a result drops the edits under way too.
            reserve(ed, buf, generation, CancelToken::never())
        }
    })??;
    let reviewed = if finished && !truncated {
        let expected = apply::expected_tree(core, buf).await?;
        let taken = checkpoint::take_if(
            core,
            &repo,
            &key,
            session,
            "reviewed",
            CancelToken::detached(),
            (
                Capture::Reviewed {
                    base: &base,
                    expected: &expected,
                },
                turn,
            ),
        )
        .await?;
        Some(taken.at)
    } else {
        None
    };
    core.update(|cx| {
        if let (Some(id), Some(at)) = (session, &reviewed) {
            hub::set_review_base(cx, id, at);
            crate::resume::remember_review(cx, id, at);
        }
        let ed = cx.editor();
        let summary = Summary {
            finished,
            kept: counts.kept,
            rejected: counts.rejected,
            pending: counts.pending,
            reviewed: reviewed.clone(),
        };
        if let Some(Subject::Checkpoint(c)) = state_mut(ed, buf).map(|s| &mut s.subject)
            && let Some(reply) = c.reply.take()
        {
            let _ = reply.send(summary);
        }
        ed.kill_buffer(buf);
        ed.message(match reviewed {
            Some(at) => format!("Reviewed: checkpoint {} taken", at.n),
            None if finished && truncated => String::from(
                "The diff was cut short. No checkpoint taken. The next review starts at the same checkpoint.",
            ),
            None => String::from("Review ended; the files stay as they are"),
        });
    })?;
    Ok(())
}

struct ReviewProvider;

impl BufferProvider for ReviewProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        Box::pin(async move {
            let again = cx.read(|r| match state(r.editor(), buf).map(|s| &s.subject) {
                Some(Subject::Checkpoint(c)) => Some((c.repo.clone(), c.at.clone())),
                _ => None,
            })?;
            if let Some((repo, at)) = again {
                if cx.read(|r| state(r.editor(), buf).is_some_and(|s| s.reading.is_some()))? {
                    return Err(busy());
                }
                // A write in progress still needs the old diff, so it blocks the refresh.
                let generation = cx.read(|r| state(r.editor(), buf).map(|s| s.generation))?;
                let turn = cx.update(|cx| {
                    let ed = cx.editor();
                    let cancel = provider::current(ed, buf)
                        .and_then(|g| provider::token(ed, buf, g))
                        .unwrap_or_else(CancelToken::detached);
                    reserve(ed, buf, generation.ok_or_else(not_a_review)?, cancel)
                })??;
                diff_again(&cx, buf, &repo, &at, (*turn).clone()).await?;
            }
            let generation = cx.read(|r| provider::current(r.editor(), buf))?;
            render_as(&cx, buf, generation).await
        })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("an agent's changes under review")
    }
}

async fn diff_again(
    cx: &AsyncCx,
    buf: BufferId,
    repo: &RepoHandle,
    at: &CheckpointRef,
    cancel: CancelToken,
) -> CmdResult {
    let (snapshot, stream, mut files) = checkpoint_stream(cx, buf, repo, at, &cancel).await?;
    let mut diff = DiffSet::default();
    while let Some(batch) = files.recv().await {
        diff.merge(batch);
    }
    stream.finished().await.map_err(checkpoint::git_error)?;
    let (before, edited) = cx
        .read(|r| {
            let review = state(r.editor(), buf)?;
            Some((Arc::clone(&review.keyed.diff), Arc::clone(&review.edited)))
        })?
        .ok_or_else(not_a_review)?;
    let (keyed, kept) = cx
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            let keyed = Keyed::new(diff);
            let kept = matching_edits(&before, &edited, &keyed);
            (keyed, kept)
        })
        .await?;
    if cancel.is_cancelled() {
        return Err(CmdError::Cancelled);
    }
    cx.update(|cx| {
        let ed = cx.editor();
        note_quotes(ed, buf, private_files(&keyed.diff, &repo.paths().worktree));
        if let Some(Subject::Checkpoint(c)) = state_mut(ed, buf).map(|s| &mut s.subject) {
            c.snapshot = snapshot;
        }
        replace_diff(ed, buf, keyed, &kept);
    })?;
    Ok(())
}

pub(super) fn replace_diff(ed: &mut Editor, buf: BufferId, keyed: Keyed, kept: &[Unit]) {
    let Some(review) = state_mut(ed, buf) else {
        return;
    };
    review.decisions.retain_in(&keyed);
    if review.is_checkpoint() {
        // A rejected change on disk has been made again unless its inverse is still unsaved.
        let mut restored = std::mem::take(&mut review.restored);
        restored.retain(|&key, _| review.decisions.by_key(key) == Decision::Rejected);
        restored.retain(|_, saved| saved.unsaved(ed));
        let Some(review) = state_mut(ed, buf) else { return };
        review
            .decisions
            .retain_rejections(|key| restored.contains_key(&key));
        review.restored = restored;
        apply::remap_saves(review, &keyed);
    }
    let Some(review) = state_mut(ed, buf) else { return };
    review.edited = Arc::default();
    for &unit in kept {
        if review.decisions.of(&keyed, unit) == Decision::Pending {
            review.decisions.set(&keyed, unit, Decision::Kept);
        }
    }
    review.shown.tally = Tally::of(&keyed, &review.decisions);
    review.keyed = Arc::new(keyed);
    review.generation += 1;
}

struct ReviewBehavior {
    buf: BufferId,
}

impl ListBehavior for ReviewBehavior {
    fn visit(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            let restored = cx.update(|cx| {
                let ed = cx.editor();
                ed.flush(buf);
                let review = state(ed, buf)?;
                let item = ed.buffers.get(buf)?.items.get(item)?;
                let at = unit_ref(item).filter(|at| at.generation == review.generation)?;
                let name = review.decisions.restored_name(&review.keyed, at.unit.file)?;
                let Subject::Checkpoint(c) = &review.subject else {
                    return None;
                };
                let mut target = item.target.clone()?;
                if let Target::Location { file, .. } = &mut target {
                    *file = FileRef::Path(name.under(&c.repo.paths().worktree));
                }
                Some(target)
            })?;
            match restored {
                Some(target) => visit_resolved(&cx, buf, target, how, Flash::Locations).await,
                None => visit_target(&cx, buf, item, how).await,
            }
        })
    }

    fn editable(&self) -> Option<Rc<dyn EditTarget>> {
        Some(Rc::new(ReviewEdit {
            buf: self.buf,
            listed: OnceCell::new(),
        }))
    }
}

struct ReviewEdit {
    buf: BufferId,
    listed: OnceCell<Rc<Listed>>,
}

/// A decision already in flight can change which hunks are editable after fields are numbered.
pub(crate) struct Listed {
    generation: u64,
    /// Each field's line: its hunk, and its index in the hunk's body.
    lines: Vec<(Unit, usize)>,
}

fn editable_hunks(review: &ReviewState) -> impl Iterator<Item = (Unit, &FileDiff, &Hunk)> {
    review.keyed.units().iter().filter_map(move |&unit| {
        if review.decisions.of(&review.keyed, unit) == Decision::Rejected {
            return None;
        }
        let file = review.keyed.diff.files.get(unit.file)?;
        if review.is_checkpoint() && !model::in_buffer(file) {
            return None;
        }
        let hunk = file.hunks.get(unit.hunk_index()?)?;
        Some((unit, file, hunk))
    })
}

fn on_new_side(kind: LineKind) -> bool {
    matches!(kind, LineKind::Context | LineKind::Added)
}

fn body_lines(text: &Text, section: Range<Pos>, count: usize) -> Vec<Range<Pos>> {
    let mut lines = Vec::with_capacity(count);
    let mut at = section.start;
    let mut start: Option<Pos> = None;
    for chunk in text.chunks(section.clone()) {
        for (i, byte) in chunk.bytes().enumerate() {
            if byte != b'\n' {
                continue;
            }
            let end = at + i;
            if let Some(line_start) = start {
                lines.push(line_start..end);
                if lines.len() == count {
                    return lines;
                }
            }
            start = Some(end + 1);
        }
        at += chunk.len();
    }
    if let Some(line_start) = start.filter(|s| *s < section.end) {
        lines.push(line_start..section.end);
    }
    lines
}

impl EditTarget for ReviewEdit {
    /// With `diff.suppressBlankEmpty`, a blank line has no prefix and needs an empty field.
    fn fields(&self, cx: &ReadCx<'_>, buf: BufferId) -> Vec<FieldSpec> {
        let ed = cx.editor();
        let (Some(review), Some(buffer)) = (state(ed, buf), ed.buffers.get(buf)) else {
            return Vec::new();
        };
        if review.reading.is_some()
            || review.is_busy()
            || review.applied()
            || review.displayed != Some(review.generation)
        {
            return Vec::new();
        }
        let mut sections: FxHashMap<Unit, (ItemKey, Range<Pos>)> = FxHashMap::default();
        for (key, range, item) in buffer.items.iter() {
            if let Some(at) =
                unit_ref(item).filter(|u| u.generation == review.generation && u.unit.hunk_index().is_some())
            {
                sections.insert(at.unit, (key, range));
            }
        }
        let text = buffer.text();
        let mut fields = Vec::new();
        let mut lines = Vec::new();
        for (unit, file, hunk) in editable_hunks(review) {
            let Some((key, section)) = sections.get(&unit).cloned() else {
                return Vec::new();
            };
            let kinds: Vec<LineKind> = file.hunk_lines(hunk).map(|l| l.kind).collect();
            let ranges = body_lines(text, section, kinds.len());
            if ranges.len() != kinds.len() {
                return Vec::new();
            }
            for (j, (range, kind)) in ranges.into_iter().zip(kinds).enumerate() {
                if on_new_side(kind) {
                    // Leave the diff prefix (` ` or `+`) outside the field.
                    let start = (range.start + 1).min(range.end);
                    fields.push(FieldSpec::new(start..range.end, Some(key)));
                    lines.push((unit, j));
                }
            }
        }
        let listed = Listed {
            generation: review.generation,
            lines,
        };
        // A second reading for one session would give its fields another meaning.
        if self.listed.set(Rc::new(listed)).is_err() {
            return Vec::new();
        }
        fields
    }

    fn policy(&self) -> EditPolicy {
        EditPolicy::Retry
    }

    fn commit(&self, cx: AsyncCx, edits: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport> {
        let (buf, listed) = (self.buf, self.listed.get().cloned());
        Box::pin(async move {
            match listed {
                Some(listed) => commit_edits(&cx, buf, &listed, edits).await,
                None => refused(&edits, &not_a_review()),
            }
        })
    }

    fn ended(&self, cx: &mut Cx<'_>, buf: BufferId) {
        refresh_title(cx, buf);
    }
}

#[derive(Clone)]
pub(crate) struct EditedSide {
    pub unit: Unit,
    pub lines: Vec<SideLine>,
    pub fields: Vec<usize>,
}

pub(crate) fn edited_sides(
    review: &ReviewState,
    listed: &Listed,
    edits: &[FieldEdit],
) -> Option<Vec<EditedSide>> {
    /// Body line indices map to the last edit of each line. Keep all contributing field indices.
    type Changed = (Unit, FxHashMap<usize, Arc<str>>, Vec<usize>);
    let mut by_unit: Vec<Changed> = Vec::new();
    let mut index: FxHashMap<Unit, usize> = FxHashMap::default();
    for edit in edits {
        let &(unit, j) = listed.lines.get(edit.field)?;
        let i = *index.entry(unit).or_insert_with(|| {
            by_unit.push((unit, FxHashMap::default(), Vec::new()));
            by_unit.len() - 1
        });
        let (_, changed, fields) = by_unit.get_mut(i)?;
        changed.insert(j, Arc::clone(&edit.new));
        fields.push(edit.field);
    }
    by_unit
        .into_iter()
        .map(|(unit, mut changed, fields)| {
            let file = review.keyed.diff.files.get(unit.file)?;
            let hunk = file.hunks.get(unit.hunk_index()?)?;
            let mut lines: Vec<SideLine> = Vec::new();
            let mut on_new = false;
            for (j, line) in file.hunk_lines(hunk).enumerate() {
                match line.kind {
                    LineKind::Context | LineKind::Added => {
                        let text = match changed.remove(&j) {
                            Some(new) => new.to_string(),
                            None => {
                                String::from_utf8_lossy(line.text.get(1..).unwrap_or_default()).into_owned()
                            }
                        };
                        let crlf = line.code.ends_with(b"\r");
                        lines.extend(text.split('\n').map(|part| {
                            let mut text = part.to_owned();
                            if crlf && !text.ends_with('\r') {
                                text.push('\r');
                            }
                            SideLine { text, newline: true }
                        }));
                        on_new = true;
                    }
                    LineKind::Removed => on_new = false,
                    LineKind::NoNewline => {
                        if on_new && let Some(last) = lines.last_mut() {
                            last.newline = false;
                        }
                    }
                }
            }
            changed.is_empty().then_some(EditedSide { unit, lines, fields })
        })
        .collect()
}

/// Context can join or split hunks. Check each replacement by its base lines and exact new text.
pub(super) fn matching_edits(before: &DiffSet, edited: &[EditedSide], after: &Keyed) -> Vec<Unit> {
    if edited.is_empty() {
        return Vec::new();
    }
    let mut expected: FxHashMap<_, FxHashMap<_, _>> = FxHashMap::default();
    for edit in edited {
        let file = &before.files[edit.unit.file];
        let Some(i) = edit.unit.hunk_index() else { continue };
        let hunk = &file.hunks[i];
        let old = model::side(file, hunk, model::Side::Old);
        let from = Text::from(model::joined(&old).as_str());
        let to = Text::from(model::joined(&edit.lines).as_str());
        let changes = expected.entry(&file.path).or_default();
        // FileDiff::changes counts lines from one.
        let first = model::first_line(hunk.old) + 1;
        for (removed, added) in ned_git::diff_model::line_changes(&from, &to) {
            let range = first + removed.start..first + removed.end;
            changes.insert(range, &edit.lines[added.start as usize..added.end as usize]);
        }
    }
    after
        .units()
        .iter()
        .filter_map(|&unit| {
            let file = &after.diff.files[unit.file];
            let expected = expected.get(&file.path)?;
            let hunk = file.hunks.get(unit.hunk_index()?)?;
            let first = model::first_line(hunk.new) + 1;
            let lines = model::side(file, hunk, model::Side::New);
            let matches = file.changes(hunk).into_iter().all(|(old, new)| {
                let added = (new.start - first) as usize..(new.end - first) as usize;
                expected.get(&old).is_some_and(|&want| want == &lines[added])
            });
            matches.then_some(unit)
        })
        .collect()
}

pub(crate) fn refused(edits: &[FieldEdit], why: &CmdError) -> CommitReport {
    let why: Arc<str> = why.to_string().into();
    CommitReport {
        rejected: edits.iter().map(|edit| (edit.field, Arc::clone(&why))).collect(),
        ..CommitReport::default()
    }
}

async fn commit_edits(core: &AsyncCx, buf: BufferId, listed: &Listed, edits: Vec<FieldEdit>) -> CommitReport {
    let reserved = core.update(|cx| {
        check_decision(cx, buf)?;
        let ed = cx.editor();
        let review = state(ed, buf).ok_or_else(not_a_review)?;
        if review.applied() {
            return Err(CmdError::user(
                "The proposal was applied. Edit the file buffer instead",
            ));
        }
        let checkpoint = review.is_checkpoint();
        let turn = reserve(ed, buf, listed.generation, CancelToken::never())?;
        Ok((checkpoint, turn))
    });
    let (checkpoint, turn) = match reserved.map_err(CmdError::from).and_then(|r| r) {
        Ok(reserved) => reserved,
        Err(err) => return refused(&edits, &err),
    };
    let report = if checkpoint {
        apply::commit_checkpoint_edits(core, buf, listed, edits).await
    } else {
        proposal::commit_edits(core, buf, listed, edits).await
    };
    drop(turn);
    // Refresh waits for the edit session to end.
    let _ = provider::refresh(core, buf, Refresh::Rerun).await;
    report
}

type Run = fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>;

const COMMANDS: [(&str, &str, Run); 7] = [
    (
        "review.keep",
        "In an agent review (`agents.review`): keep the hunk at point, or every hunk of the file at point: a \
         proposal applies it at the end, a checkpoint's is marked reviewed.",
        |core, inv, _| Box::pin(keep(core, inv, false)),
    ),
    (
        "review.keep_all",
        "In an agent review (`agents.review`): keep every hunk of the review except a checkpoint's rejected \
         ones, which rejecting already restored; `review.undo` brings such a hunk back.",
        |core, inv, _| Box::pin(keep(core, inv, true)),
    ),
    (
        "review.reject",
        "In an agent review (`agents.review`): reject the hunk at point, or every hunk of the file at point: \
         a proposal leaves it out, a checkpoint's is put back as it was, after a question. \
         To retry a failed save, repeat this command on the rejected checkpoint hunk before refreshing.",
        |core, inv, _| Box::pin(reject(core, inv, false)),
    ),
    (
        "review.reject_all",
        "In an agent review (`agents.review`): reject every hunk of the review that is not kept.",
        |core, inv, _| Box::pin(reject(core, inv, true)),
    ),
    (
        "review.undo",
        "In an agent review (`agents.review`): take back the decision about the hunk at point; a rejected \
         hunk of a checkpoint is applied again.",
        |core, inv, args| Box::pin(undo(core, inv, args)),
    ),
    (
        "review.finish",
        "Finish an agent review by applying the kept proposal hunks or taking a `reviewed` checkpoint. \
         After a proposal save fails, repeat this command to retry the save. \
         Refresh a session review if the turn or worktree changed.",
        |core, inv, args| Box::pin(finish(core, inv, args)),
    ),
    (
        "review.abort",
        "End an agent review and reject a pending proposal. Edits already applied to files or buffers \
         stay in place, including a proposal whose save failed.",
        |core, inv, args| Box::pin(abort(core, inv, args)),
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let list_mode = ned_core::mode::named(reg.editor(), "list")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the list mode is not defined")))?;
    let owner = reg.unit();
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferRenamed,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        owner,
        callback: Callback::Rust(Rc::new(renamed)),
    });
    reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(REVIEW_MODE),
        kind: ModeKind::Major,
        parent: Some(list_mode),
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Review")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from("An agent's changes under review: a proposal, or the changes since a checkpoint."),
    })?;
    let parents = [reg.keymap("list"), reg.keymap(SECTION_MAP)];
    map::define(reg, MODE_MAP, None, Some(&parents))?;
    let faces = Faces::register(reg);
    reg.extension(faces);
    ned_core::decor::namespace(reg.editor(), DECOR_NAMESPACE);
    for (name, doc, run) in COMMANDS {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&["agent-review"]),
            name,
            doc,
            Handler::Async(run),
        ))?;
    }
    Ok(())
}

// The harness registers the library's faces. Unit tests have their own extension type.
#[cfg(test)]
pub(crate) fn register_test_faces(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let unit = ed.units.open("review");
    let mut reg = Registrar::new(ed, unit, ned_core::registry::OwnerClass::Base);
    let faces = Faces::register(&mut reg);
    reg.extension(faces);
}

#[cfg(test)]
mod tests {
    use ned_app::headless::{Harness, HarnessOpts};
    use ned_core::list::editable;
    use ned_core::proposal::{Proposal, ProposalChange};

    use super::*;

    fn reviewed() -> (Harness, BufferId) {
        let text = |first: &str, last: &str| {
            let middle: String = (2..12).map(|n| format!("line {n}\n")).collect();
            format!("{first}\n{middle}{last}\n")
        };
        let mut h = Harness::new(HarnessOpts {
            files: vec![("code.txt".into(), text("line 1", "line 12"))],
            ..HarnessOpts::default()
        })
        .expect("editor");
        h.update(register_test_faces);
        let p = Proposal {
            caller: CallerId::default(),
            target: ProposalTarget::Path(h.path("code.txt")),
            reason: Arc::from("test"),
            change: ProposalChange::Text(Text::from(text("LINE 1", "LINE 12").as_str())),
            writes: true,
            withheld: false,
        };
        h.run("review", move |core| async move {
            let base = proposal::base_of(&core, &p.target).await?;
            proposal::review_from(&core, p, base, proposal::Source::default()).await
        });
        let buf = h.update(|cx| {
            let ed = cx.editor();
            ed.buffers
                .iter()
                .find_map(|(b, _)| state(ed, b).map(|_| b))
                .expect("the review")
        });
        (h, buf)
    }

    fn hunk(n: usize) -> Unit {
        Unit::hunk(0, n)
    }

    #[test]
    fn reject_only_asks_about_files_it_can_change() {
        let patch = "diff --git draft draft\nnew file mode 100644\n\
                     diff --git fresh fresh\nnew file mode 100644\n";
        let mut diff = ned_git::parse::diff::parse(&patch.into());
        diff.files[0].protected = true;
        let mut units = model::units(&diff);
        rejectable(&diff, &mut units).unwrap();
        assert_eq!(question(&units), "Reject hunk? ");
        assert_eq!(units[0].file, 1);
        diff.files[1].protected = true;
        assert!(rejectable(&diff, &mut units).is_err());
    }

    #[test]
    fn reject_all_preserves_a_protected_hard_link_to_an_open_file() {
        let patch = "diff --git draft draft\nnew file mode 100644\n\
                     diff --git open open\n--- open\n+++ open\n@@ -1 +1 @@\n-before\n+after\n";
        let mut diff = ned_git::parse::diff::parse(&patch.into());
        diff.files[0].protected = true;
        let keyed = Keyed::new(diff);
        let mut todo = keyed.units().to_vec();
        rejectable(&keyed.diff, &mut todo).unwrap();
        assert_eq!(todo, [Unit::hunk(1, 0)]);
        let mut h = Harness::new(HarnessOpts {
            files: vec![
                ("open".into(), "after\n".into()),
                ("independent".into(), "after\n".into()),
            ],
            ..Default::default()
        })
        .expect("editor");
        let open = h.path("open");
        let draft = h.path("draft");
        let independent = h.path("independent");
        let mut stats = h
            .run("check links", move |core| async move {
                let vfs = &core.services().vfs;
                vfs.hard_link(&open, &draft)
                    .await
                    .expect("the protected addition");
                vfs.lstat_many_checked(vec![draft, open, independent]).await
            })
            .expect("stats ready")
            .expect("host");
        let decisions = Decisions::default();
        assert!(linked_units(&keyed, &decisions, &todo, &[1], &stats[..2]).is_err());
        stats.swap(0, 2);
        assert!(linked_units(&keyed, &decisions, &todo, &[1], &stats[..2]).is_ok());
    }

    #[test]
    fn a_late_render_only_reuses_the_window_left_for_it() {
        use ned_core::view::Axis;

        for repurposed in [false, true] {
            let (mut h, old) = reviewed();
            for file in ["next.txt", "other.txt"] {
                let p = Proposal {
                    caller: CallerId::default(),
                    target: ProposalTarget::Path(h.path(file)),
                    reason: Arc::from("test"),
                    change: ProposalChange::Text(Text::from("new\n")),
                    writes: true,
                    withheld: false,
                };
                h.run("review", move |core| async move {
                    proposal::ide_review(&core, p, None, CancelToken::detached()).await
                });
            }
            let (next, view, expected, other, beside) = h.update(|cx| {
                let ed = cx.editor();
                let named = |name: &str| {
                    ed.buffers
                        .iter()
                        .find_map(|(b, _)| {
                            let Subject::Proposal(p) = &state(ed, b)?.subject else {
                                return None;
                            };
                            (p.name.as_ref() == name).then_some(b)
                        })
                        .unwrap()
                };
                let next = named("next.txt");
                let other = named("other.txt");
                let view = ned_core::list::target::selected_window(ed).unwrap();
                ops::delete_others(ed, view).unwrap();
                ops::show(ed, view, old).unwrap();
                let beside = ops::split_showing(cx, view, Axis::Vertical, true, None, other).unwrap();
                state_mut(cx.editor(), next).unwrap().displayed = None;
                dismiss_proposal(cx, old, Some(next));
                assert!(check_decision(cx, next).is_err());
                let expected = if repurposed {
                    let file = cx
                        .editor()
                        .create_buffer(BufferSpec::new("user", BufferKind::File));
                    ops::show(cx.editor(), view, file).unwrap();
                    file
                } else {
                    next
                };
                (next, view, expected, other, beside)
            });
            h.advance(ned_core::prompt::choice::REST);
            h.run("render", move |core| async move {
                render(&core, next).await?;
                core.update(|cx| show_proposal(cx, next))?
            })
            .unwrap()
            .unwrap();
            h.update(|cx| {
                assert_eq!(cx.editor().views.get(view).unwrap().buffer, expected);
                assert_eq!(cx.editor().views.get(beside).unwrap().buffer, other);
                assert!(check_decision(cx, next).is_err());
            });
        }
    }

    #[test]
    fn cancelling_a_render_blocks_bulk_decisions_and_finish_until_redrawn() {
        let (mut h, buf) = reviewed();
        h.run("refresh", move |core| async move {
            let generation = core.update(|cx| {
                replace_diff(cx.editor(), buf, Keyed::default(), &[]);
                state(cx.editor(), buf).expect("review").generation
            })?;
            let budget = core.services().cpu.budget();
            let permits: Vec<_> = std::iter::from_fn(|| budget.try_acquire(Prio::Interactive)).collect();
            let mut rendering = Box::pin(render(&core, buf));
            assert!(futures_util::poll!(rendering.as_mut()).is_pending());
            core.update(|cx| {
                let ed = cx.editor();
                let current = provider::current(ed, buf).expect("rendering");
                provider::token(ed, buf, current).expect("running").cancel();
            })?;
            rendering.await?;
            drop(permits);
            core.update(|cx| {
                let mut inv = crate::first_prompt::tests::invocation(cx);
                inv.buffer = buf;
                assert!(picked(cx, &inv, true).is_err());
                assert!(occupy(cx.editor(), buf, generation).is_err());
            })?;
            render(&core, buf).await?;
            core.update(|cx| occupy(cx.editor(), buf, generation).map(drop))?
        })
        .expect("ran")
        .expect("redrawn");
    }

    fn fields(h: &mut Harness, buf: BufferId) -> Vec<String> {
        h.update(|cx| {
            let ed = cx.editor();
            let ranges = editable::field_ranges(ed, buf);
            let text = ed.buffers.get(buf).expect("the review").text();
            ranges.into_iter().map(|r| text.slice(r).to_string()).collect()
        })
    }

    fn first_line(h: &mut Harness, buf: BufferId) -> String {
        h.update(|cx| {
            let text = cx.editor().buffers.get(buf).expect("the review").text();
            text.slice(text.line_range(0)).to_string()
        })
    }

    /// The rename falls between reading the field offsets and anchoring them.
    #[test]
    fn a_rename_while_an_edit_is_set_up_leaves_its_fields_in_place() {
        let (mut h, buf) = reviewed();
        let rename = move |cx: &mut Cx<'_>, owner: BufferId, name: &str| {
            cx.editor().buffers.rename(owner, name);
            renamed(cx, &[Value::Handle(ned_core::value::Handle::Buffer(owner))]).expect("heard");
        };
        let owner = h.update(|cx| {
            let ed = cx.editor();
            let owner = ed.create_buffer(BufferSpec::scratch("claude"));
            ed.buffers
                .get_mut(buf)
                .expect("the review")
                .ext
                .insert(ned_core::buffer::name::Related {
                    owner,
                    prefix: "proposal: ".into(),
                    suffix: "",
                });
            rename(cx, owner, "reader");
            owner
        });
        assert!(first_line(&mut h, buf).contains("  from reader  "));
        h.run("edit", move |core| async move {
            let renames = async {
                let editing = || core.read(|r| editable::is_editing(r.editor(), buf));
                while !editing().expect("free") {
                    tokio::task::yield_now().await;
                }
                core.update(|cx| rename(cx, owner, "a reader with a longer name"))
                    .expect("free");
            };
            futures_util::future::join(editable::start(&core, buf), renames)
                .await
                .0
        })
        .expect("started")
        .expect("editing");
        let shown = fields(&mut h, buf);
        let lines = [
            "LINE 1", "line 2", "line 3", "line 4", "line 9", "line 10", "line 11", "LINE 12",
        ];
        assert_eq!(shown, lines);
        assert!(first_line(&mut h, buf).contains("  from reader  "));
        h.run(
            "abort",
            move |core| async move { editable::abort(&core, buf).await },
        )
        .expect("ended")
        .expect("aborted");
        assert!(first_line(&mut h, buf).contains("  from a reader with a longer name  "));
    }

    #[test]
    fn a_decision_that_ends_during_an_edit_does_not_move_it_to_another_hunk() {
        let (mut h, buf) = reviewed();
        h.update(|cx| set_decisions(cx.editor(), buf, &[hunk(0)], Decision::Rejected));
        h.run(
            "edit",
            move |core| async move { editable::start(&core, buf).await },
        )
        .expect("started")
        .expect("editing");
        assert_eq!(fields(&mut h, buf), ["line 9", "line 10", "line 11", "LINE 12"]);
        h.update(|cx| {
            set_decisions(cx.editor(), buf, &[hunk(0)], Decision::Pending);
            let last = editable::field_ranges(cx.editor(), buf)[3].end;
            let mut tx = cx.edit(buf).expect("writable");
            tx.insert(last, "!").expect("in the last field");
        });
        h.run(
            "commit",
            move |core| async move { editable::commit(&core, buf).await },
        )
        .expect("ended")
        .expect("committed");
        h.settle();
        let shown = h.update(|cx| {
            let text = cx.editor().buffers.get(buf).expect("the review").text();
            text.slice(0..text.len()).to_string()
        });
        assert!(
            shown.contains("\n-line 1\n+LINE 1\n line 2\n line 3\n line 4\n"),
            "{shown}"
        );
        assert!(shown.contains("\n-line 12\n+LINE 12!\n"), "{shown}");
    }

    #[test]
    fn dropping_the_wait_for_a_commit_keeps_its_edits() {
        let (mut h, buf) = reviewed();
        let original = h.fixture().read("code.txt").expect("original file");
        h.run(
            "edit",
            move |core| async move { editable::start(&core, buf).await },
        )
        .expect("started")
        .expect("editing");
        h.update(|cx| {
            let last = editable::field_ranges(cx.editor(), buf)[7].end;
            let mut tx = cx.edit(buf).expect("writable");
            tx.insert(last, "!").expect("in the last field");
        });
        let again = h
            .run("commit", move |core| async move {
                // Hold the worker at the proposal recomputation, even for this tiny file.
                let budget = core.services().cpu.budget();
                let permits: Vec<_> = std::iter::from_fn(|| budget.try_acquire(Prio::Interactive)).collect();
                let mut commit = Box::pin(editable::commit(&core, buf));
                loop {
                    assert!(futures_util::poll!(commit.as_mut()).is_pending());
                    if core
                        .read(|r| state(r.editor(), buf).is_some_and(ReviewState::is_busy))
                        .expect("free")
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                assert!(!core.services().cpu.is_idle());
                drop(commit);
                drop(permits);
                editable::commit(&core, buf).await
            })
            .expect("ended");
        h.settle();
        assert!(again.is_err(), "{again:?}");
        let shown = h.update(|cx| {
            let ed = cx.editor();
            assert!(!editable::is_editing(ed, buf));
            let Subject::Proposal(p) = &state(ed, buf).expect("review").subject else {
                panic!("expected a proposal");
            };
            assert!(
                p.proposed
                    .slice(0..p.proposed.len())
                    .to_cow()
                    .ends_with("LINE 12!\n")
            );
            let text = ed.buffers.get(buf).expect("the review").text();
            text.slice(0..text.len()).to_string()
        });
        assert!(shown.contains("\n-line 12\n+LINE 12!\n"), "{shown}");
        assert_eq!(h.fixture().read("code.txt").expect("unapplied file"), original);
        h.run(
            "finish",
            move |core| async move { proposal::finish(&core, buf).await },
        )
        .expect("ended")
        .expect("finished");
        assert_eq!(
            h.fixture().read("code.txt").expect("applied file"),
            original.replace("line 12\n", "LINE 12!\n")
        );
    }

    #[test]
    fn edits_without_their_lines_are_refused() {
        let (mut h, buf) = reviewed();
        for listed in [false, true] {
            let report = h
                .run("commit", move |core| async move {
                    let target = ReviewBehavior { buf }.editable().expect("an edit target");
                    if listed {
                        let fields = core.read(|r| target.fields(r, buf)).expect("free");
                        assert!(!fields.is_empty());
                    }
                    let edit = FieldEdit {
                        field: if listed { usize::MAX } else { 0 },
                        item: None,
                        old: "LINE 1".into(),
                        new: "LINE 1!".into(),
                    };
                    target.commit(core, vec![edit]).await
                })
                .expect("ended");
            assert_eq!((report.applied, report.rejected.len()), (0, 1));
        }
    }
}
