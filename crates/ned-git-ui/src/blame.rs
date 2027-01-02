// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Inline blame reads visible lines first, then the whole file.
//! Blame-line mode keeps the buffer editable, so incoming chunks must follow intervening edits.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::clock::Clock;
use ned_base::{
    BatchLimits, BufferId, CancelToken, FaceId, FrameId, Pos, StateId, Version, ViewId, batch_channel,
};
use ned_core::buffer::{BufferFlags, BufferKind};
use ned_core::clipboard::CopyRequest;
use ned_core::command::Args;
use ned_core::command::StaticPlace;
use ned_core::edit::commit::BufferChange;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::hooks::HookErrors;
use ned_core::event::kinds::EventKind;
use ned_core::face::fringe::BAR_MARKS;
use ned_core::face::{ColorRef, FaceSpec};
use ned_core::files::encoding::{FileForm, encode};
use ned_core::list::index::Visit;
use ned_core::modal::state::SPECIAL;
use ned_core::mode::def::ModePredicate;
use ned_core::mode::{ModeDef, ModeKind, activate};
use ned_core::option::opt;
use ned_core::prompt::annotation::cells;
use ned_core::prompt::echo;
use ned_core::redisplay::modeline::{Span, WorkNotice, set_process, set_running_process};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::pointer::OnHover;
use ned_core::view::view::with_layout;
use ned_core::{
    AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, TaskHandle, TaskScope,
};
use ned_git::ops::BlameQuery;
use ned_git::parse::blame::{BlameBatch, BlameChunk, BlameCommit};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::{Interest, RepoEvent, RepoHandle, Scopes};
use ned_text::{
    ChangeSet, DecorFilter, DecorKind, DecorScope, Decoration, EolStyle, FringeItem, FringeSide, Gravity,
    Selection, StyledText, Text,
};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, oneshot};
use tokio_util::bytes::Bytes;

use crate::AsyncRun;
use crate::SyncRun;
use crate::diff_buffer;
use crate::diff_look::merged;
use crate::log;
use crate::revision::{self, Rev};
use crate::sections::{self, mode_def};

pub const BLAME_MODE: &str = "git-blame";

pub const BLAME_LINE_MODE: &str = "git-blame-line";

ned_core::declare_options! {
    /// Show the current line's commit in the echo area when opening a file in a Git worktree.
    pub BLAME_LINE: bool = "git.blame_line", default false, scopes GLOBAL, example true;
}

const NAMESPACE: &str = "git-blame";

const ANNOTATION_NAMESPACE: &str = "git-blame-annotation";

const ANNOTATION_GAP: u16 = 4;

/// Draw after inline diagnostics (100) so blame cannot push them off the row.
const ANNOTATION_PRIORITY: i32 = 200;

/// Git uses an all-zero object ID for lines with no commit yet.
const NOT_COMMITTED: &str = "0000000000000000000000000000000000000000";

const AGES: usize = 8;

/// Cutoffs in seconds for a day, a week, one month, three months, six months, a year and two years.
const AGE_STEPS: [i64; AGES - 1] = [
    86_400,
    604_800,
    2_629_746,
    3 * 2_629_746,
    6 * 2_629_746,
    31_556_952,
    2 * 31_556_952,
];

fn age_step(time: i64, now: i64) -> usize {
    let age = now.saturating_sub(time);
    AGE_STEPS.iter().filter(|&&step| age >= step).count()
}

pub const BLAME_MENU: &str = "git.blame_menu";

/// Keep the fallback used before menus load in sync with the blame menu.
const DEFAULT_ARGS: &[&str] = &["-w"];

fn default_args() -> Vec<Arc<str>> {
    DEFAULT_ARGS.iter().map(|a| Arc::from(*a)).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Addition,
    Removal,
    /// The last commit in which it still exists, after a blob's revision (`final`).
    Final,
}

/// `echo` selects editable git-blame-line mode.
#[derive(Clone, Copy, Debug)]
struct How {
    kind: Kind,
    echo: bool,
}

impl How {
    const ADDITION: How = How {
        kind: Kind::Addition,
        echo: false,
    };
}

#[derive(Clone, Debug)]
struct Chunk {
    /// The first line (0-based) and how many.
    first: u32,
    lines: u32,
    oid: Arc<str>,
    /// The file's name in the commit.
    filename: RepoPath,
    commit: Arc<BlameCommit>,
    /// Blame omits the removing commit's headers. Keep its short hash for display.
    removed: Option<Arc<str>>,
}

type Shorts = HashMap<String, Arc<str>>;

impl Chunk {
    /// In reverse blame, `previous` is the next commit, which removed the lines.
    fn of(chunk: &BlameChunk, kind: Kind, shorts: &Shorts) -> Chunk {
        let removed = match &chunk.previous {
            Some((oid, filename)) if kind == Kind::Removal => Some((oid, filename)),
            _ => None,
        };
        let (oid, filename) = removed.unwrap_or((&chunk.oid, &chunk.filename));
        Chunk {
            first: chunk.final_line.saturating_sub(1),
            lines: chunk.lines,
            oid: Arc::from(oid.as_str()),
            filename: filename.clone(),
            commit: Arc::clone(&chunk.commit),
            removed: removed.map(|(oid, _)| {
                shorts
                    .get(oid)
                    .cloned()
                    .unwrap_or_else(|| Arc::from(oid.as_str()))
            }),
        }
    }

    fn not_committed(first: u32, lines: u32, file: &RepoPath) -> Chunk {
        Chunk {
            first,
            lines,
            oid: Arc::from(NOT_COMMITTED),
            filename: file.clone(),
            commit: Arc::default(),
            removed: None,
        }
    }

    fn uncommitted(&self) -> bool {
        self.oid.bytes().all(|b| b == b'0')
    }

    fn annotation(&self, now: i64) -> String {
        if self.uncommitted() || self.removed.is_some() {
            return self.heading();
        }
        let c = &self.commit;
        format!(
            "{}  {}  {}",
            c.author,
            log::age(c.committer_time, now, false),
            c.summary
        )
    }

    fn age_step(&self, now: i64) -> usize {
        if self.uncommitted() {
            0
        } else {
            age_step(self.commit.committer_time, now)
        }
    }

    fn heading(&self) -> String {
        if self.uncommitted() {
            return "Not Yet Committed".to_owned();
        }
        if let Some(short) = &self.removed {
            return format!("Removed in {short}");
        }
        let c = &self.commit;
        format!("{:<20} {} {}", c.author, log::date(c.committer_time), c.summary)
    }
}

/// Chunks arrive out of order and must stay disjoint.
#[derive(Clone, Debug, Default)]
struct Chunks(BTreeMap<u32, Chunk>);

impl Chunks {
    /// Redraw the full extent of any visible-range chunks the whole-file pass replaces.
    fn add(&mut self, chunk: Chunk) -> Range<u32> {
        let mut lines = chunk.first..chunk.first + chunk.lines;
        let reaching_in = self
            .0
            .range(..chunk.first)
            .next_back()
            .filter(|(_, before)| before.first + before.lines > chunk.first)
            .map(|(&first, _)| first);
        let covered: Vec<u32> = reaching_in
            .into_iter()
            .chain(self.0.range(lines.clone()).map(|(&first, _)| first))
            .collect();
        for first in covered {
            if let Some(old) = self.0.remove(&first) {
                lines.start = lines.start.min(old.first);
                lines.end = lines.end.max(old.first + old.lines);
            }
        }
        self.0.insert(chunk.first, chunk);
        lines
    }

    fn at(&self, line: u32) -> Option<&Chunk> {
        let (_, chunk) = self.0.range(..=line).next_back()?;
        (line < chunk.first + chunk.lines).then_some(chunk)
    }

    fn iter(&self) -> impl Iterator<Item = &Chunk> {
        self.0.values()
    }

    fn cut(&mut self, Splice { at, old, new }: Splice) {
        let end = at + old;
        if old == new {
            // Later keys stay valid. Only the two boundary chunks can need splitting.
            let rest = self.at(end).filter(|c| c.first < end).cloned();
            if let Some((_, before)) = self.0.range_mut(..at).next_back()
                && before.first + before.lines > at
            {
                before.lines = at - before.first;
            }
            while let Some((&first, _)) = self.0.range(at..end).next() {
                self.0.remove(&first);
            }
            if let Some(mut rest) = rest {
                rest.lines -= end - rest.first;
                rest.first = end;
                self.0.insert(end, rest);
            }
            return;
        }
        let mut after = self.0.split_off(&at);
        if let Some(reaching) = self.0.values_mut().next_back().filter(|c| c.first + c.lines > at) {
            let rest = Chunk {
                first: at,
                lines: reaching.first + reaching.lines - at,
                ..reaching.clone()
            };
            reaching.lines = at - reaching.first;
            after.insert(at, rest);
        }
        for mut chunk in after.into_values() {
            let last = chunk.first + chunk.lines;
            if last <= end {
                continue;
            }
            let first = chunk.first.max(end);
            chunk.lines = last - first;
            chunk.first = first - end + at + new;
            self.0.insert(chunk.first, chunk);
        }
    }

    fn splice(&mut self, splice: Splice, file: &RepoPath) {
        if splice.old == splice.new {
            let end = splice.at + splice.new;
            let mut line = splice.at;
            while line < end
                && let Some(c) = self.at(line).filter(|c| c.uncommitted())
            {
                line = c.first + c.lines;
            }
            if line >= end {
                return;
            }
        }
        self.cut(splice);
        if splice.new > 0 {
            let put = Chunk::not_committed(splice.at, splice.new, file);
            self.0.insert(splice.at, put);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Splice {
    at: u32,
    old: u32,
    new: u32,
}

/// Apply edits last to first to keep line numbers relative to `before`.
/// Trim unchanged boundary lines so they keep their commits.
fn splices(before: &Text, after: &Text, changes: &ChangeSet) -> Vec<Splice> {
    (0..changes.edits().len())
        .rev()
        .filter_map(|i| {
            let (at, post) = (&changes.edits()[i].at, changes.post_range(i));
            let (mut old_at, mut new_at) = (before.line_of(at.start), after.line_of(post.start));
            let mut old = before.line_of(at.end) - old_at + 1;
            let mut new = after.line_of(post.end) - new_at + 1;
            while old > 0 && new > 0 && same_line(before, old_at, after, new_at) {
                (old_at, new_at, old, new) = (old_at + 1, new_at + 1, old - 1, new - 1);
            }
            while old > 0 && new > 0 && same_line(before, old_at + old - 1, after, new_at + new - 1) {
                (old, new) = (old - 1, new - 1);
            }
            (old > 0 || new > 0).then_some(Splice { at: old_at, old, new })
        })
        .collect()
}

fn same_line(before: &Text, a: u32, after: &Text, b: u32) -> bool {
    let (a, b) = (
        before.slice(before.line_range(a)),
        after.slice(after.line_range(b)),
    );
    a.len() == b.len()
        && a.chunks()
            .flat_map(str::bytes)
            .eq(b.chunks().flat_map(str::bytes))
}

fn moved(chunk: Chunk, edited: &[Splice]) -> impl Iterator<Item = Chunk> {
    let mut pieces = Chunks::default();
    pieces.0.insert(chunk.first, chunk);
    for &splice in edited {
        pieces.cut(splice);
    }
    pieces.0.into_values()
}

struct Pending {
    task: TaskHandle,
    disk: Option<FileForm>,
    copy: Option<(u32, oneshot::Sender<Chunk>)>,
    /// Move incoming chunks through edits made since the read started.
    edits: Vec<Splice>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.task.cancel();
    }
}

struct Blaming {
    repo: RepoHandle,
    /// The visited path, which can change before the rename event is delivered.
    path: Option<PathBuf>,
    file: RepoPath,
    chunks: Chunks,
    /// Chunks use the text version from the last change event, which may lag the buffer.
    text: Text,
    version: Version,
    pending: Option<Pending>,
    pointed: Option<(ViewId, u32)>,
    hovered: Option<(ViewId, u32)>,
    said: Option<String>,
    clock: Arc<dyn Clock>,
    /// Whether the buffer was read-only before.
    read_only: bool,
    /// The modal state before.
    state: Option<StateId>,
    notice: Option<WorkNotice>,
    faces: BlameFaces,
    how: How,
    args: Vec<Arc<str>>,
    follow: Option<FollowHead>,
    /// `HEAD` moved while the buffer was hidden. Reread when it becomes visible.
    outdated: bool,
}

#[derive(Clone, Copy, Debug)]
struct BlameFaces {
    ages: [FaceId; AGES],
    annotation: FaceId,
}

struct BlameRead {
    args: Vec<String>,
    first: Option<(u32, u32)>,
}

impl BlameRead {
    /// `shown` is zero-based. Git counts from one and rejects a start past EOF.
    fn new(args: &[Arc<str>], lines: u32, shown: (u32, u32)) -> BlameRead {
        let args = args.iter().map(ToString::to_string).collect();
        let whole = shown.0 == 0 && shown.1.saturating_add(1) >= lines;
        let first = (lines > 0 && !whole).then(|| {
            let start = (shown.0 + 1).min(lines);
            (start, (shown.1 + 1).clamp(start, lines))
        });
        BlameRead { args, first }
    }

    async fn run(
        self,
        core: &AsyncCx,
        b: BufferId,
        repo: &RepoHandle,
        file: &RepoPath,
        contents: Option<(Text, FileForm)>,
    ) -> CmdResult {
        let contents = match contents {
            Some((text, form)) => Some(encoded(core, text, form).await?),
            None => None,
        };
        if let Some((start, end)) = self.first {
            let mut quick = self.args.clone();
            quick.extend(["-L".to_owned(), format!("{start},{end}")]);
            // The whole-file read can succeed even if a concurrent edit invalidated this range.
            if let Err(CmdError::Cancelled) = read(core, b, repo, file, quick, contents.clone()).await {
                return Err(CmdError::Cancelled);
            }
        }
        read(core, b, repo, file, self.args, contents).await
    }
}

pub(crate) async fn encoded(core: &AsyncCx, text: Text, form: FileForm) -> Result<Bytes, CmdError> {
    core.services()
        .cpu
        .run(ned_base::Prio::Interactive, CancelToken::detached(), move |_| {
            encode(&text, &form.written_meta())
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
        .map_err(|err| CmdError::user(err.to_string()))
}

fn start(
    cx: &mut Cx<'_>,
    b: BufferId,
    view: Option<ViewId>,
    repo: RepoHandle,
    file: RepoPath,
    what: BlameRead,
    how: How,
) -> CmdResult {
    stop(cx, b);
    if !how.echo {
        line_mode(cx, b, false)?;
    }
    cx.editor().flush(b);
    let clock = Arc::clone(&cx.services().clock);
    let ed = cx.editor();
    let faces = *ed
        .ext
        .get::<BlameFaces>()
        .ok_or_else(|| CmdError::user("git is not set up"))?;
    let buffer = ed.buffers.get_mut(b).ok_or_else(|| CmdError::user("No buffer"))?;
    let read_only = buffer.flags.contains(BufferFlags::READ_ONLY);
    let (text, version) = (buffer.text().clone(), buffer.version());
    let contents = (how.echo && buffer.modified()).then(|| (text.clone(), buffer.form()));
    if !how.echo {
        buffer.flags.insert(BufferFlags::READ_ONLY);
    }
    let state = ned_core::modal::current(ed, b);
    let pointed = view.and_then(|v| point_line(ed, v, b).map(|line| (v, line)));
    let buffer = ed.buffers.get_mut(b).ok_or_else(|| CmdError::user("No buffer"))?;
    if !how.echo {
        buffer.ext.insert(OnHover(on_hover));
    }
    // The mode's setup hook would start another repository lookup without this state.
    buffer.ext.insert(Blaming {
        path: buffer.file.as_ref().map(|f| f.path.clone()),
        repo: repo.clone(),
        file,
        chunks: Chunks::default(),
        text,
        version,
        pending: None,
        pointed,
        hovered: None,
        said: None,
        clock,
        read_only,
        state,
        notice: None,
        faces,
        how,
        args: what.args.iter().map(|a| Arc::from(a.as_str())).collect(),
        follow: None,
        outdated: false,
    });
    if let Some(mode) = ned_core::mode::named(cx.editor(), mode_of(how)) {
        activate::set_minor(cx, b, mode, true, HookErrors::default())
            .map_err(|e| CmdError::user(e.to_string()))?;
    }
    // Special state makes the blame keys reachable.
    if !how.echo
        && let Some(special) = cx.editor().reg.states.id(SPECIAL)
    {
        let _ = ned_core::modal::enter(cx, b, special);
    }
    read_in(cx, b, what, contents);
    if how.kind == Kind::Addition {
        let follow = FollowHead::new(cx, b, &repo);
        if let Some(blaming) = blaming_mut(cx.editor(), b) {
            blaming.follow = Some(follow);
        }
    }
    Ok(())
}

/// Start both passes from disk or from the same copy of the buffer.
fn read_in(cx: &mut Cx<'_>, b: BufferId, what: BlameRead, contents: Option<(Text, FileForm)>) {
    let Some(buffer) = cx.editor().buffers.get(b) else {
        return;
    };
    let Some(blaming) = buffer.ext.get::<Blaming>() else {
        return;
    };
    let (repo, file, how) = (blaming.repo.clone(), blaming.file.clone(), blaming.how);
    let disk = (how.echo && contents.is_none()).then(|| buffer.form());
    let task = cx.spawn(TaskScope::Detached, "git-blame", move |core| {
        Box::pin(async move {
            let read = what.run(&core, b, &repo, &file, contents).await;
            if let Err(CmdError::Cancelled) = read {
                return;
            }
            let new_file = how.echo
                && read.is_err()
                && (repo.snapshot().head.unborn
                    || crate::menus::read_git(&repo, &["ls-files", "--", &file.to_str_lossy()])
                        .await
                        .is_ok_and(|s| s.is_empty()));
            let _ = core.update(|cx| {
                let ed = cx.editor();
                if new_file {
                    if let Some(blaming) = blaming_mut(ed, b) {
                        blaming
                            .chunks
                            .add(Chunk::not_committed(0, blaming.text.line_count(), &file));
                    }
                    tell(ed, b);
                }
                let Some(blame) = blaming_mut(ed, b) else {
                    return;
                };
                blame.pending = None;
                let notice = blame.notice.take();
                if !new_file && let Err(err) = &read {
                    let empty = blame.chunks.0.is_empty();
                    if empty {
                        stop(cx, b);
                    }
                    let what = if empty { "git blame" } else { "Partial git blame" };
                    if how.echo && notice.is_none() {
                        cx.editor().messages.push(format!("{what}: {err}"));
                    } else {
                        cx.editor().report_error(what, err);
                    }
                }
                sections::update_mode_line(cx.editor(), b);
            });
        })
    });
    if let Some(blaming) = blaming_mut(cx.editor(), b) {
        blaming.pending = Some(Pending {
            task,
            disk,
            copy: None,
            edits: Vec::new(),
        });
    }
    sections::update_mode_line(cx.editor(), b);
}

struct FollowHead {
    _interest: Interest,
    task: TaskHandle,
}

impl Drop for FollowHead {
    fn drop(&mut self) {
        self.task.cancel();
    }
}

impl FollowHead {
    /// Subscribe before taking interest, which may refresh `HEAD` immediately.
    /// The first fresh `HEAD` is the one blame reads.
    fn new(cx: &mut Cx<'_>, b: BufferId, repo: &RepoHandle) -> FollowHead {
        let mut events = repo.subscribe();
        let followed = repo.clone();
        let task = cx.spawn(TaskScope::Detached, "git-blame head", move |core| {
            Box::pin(async move {
                let snapshot = followed.snapshot();
                let mut head = (!snapshot.stale.contains(Scopes::HEAD)).then(|| snapshot.head.oid.clone());
                loop {
                    match events.recv().await {
                        Ok(RepoEvent::Snapshot { scopes, .. }) if scopes.contains(Scopes::HEAD) => {}
                        Ok(_) => continue,
                        Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => return,
                    }
                    let now = followed.snapshot().head.oid.clone();
                    if head.replace(now.clone()).is_none_or(|was| was == now) {
                        continue;
                    }
                    if core.update(|cx| reread_when_shown(cx, b)).is_err() {
                        return;
                    }
                }
            })
        });
        FollowHead {
            _interest: repo.interest(Scopes::HEAD),
            task,
        }
    }
}

fn reread_when_shown(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    if blaming(ed, b).is_none_or(|state| state.how.kind != Kind::Addition) {
        return;
    }
    if sections::is_shown(ed, b) {
        reread(cx, b);
    } else if let Some(blaming) = blaming_mut(ed, b) {
        blaming.pending = None;
        blaming.outdated = true;
    }
}

fn reread(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    ed.flush(b);
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let (text, version) = (buffer.text().clone(), buffer.version());
    let contents = buffer.modified().then(|| (text.clone(), buffer.form()));
    let shown = shown_in_focus(ed, b);
    let Some(blaming) = blaming_mut(ed, b) else {
        return;
    };
    let what = BlameRead::new(&blaming.args, text.line_count(), shown);
    // Full blame stays visible until the new chunks replace it.
    if blaming.how.echo {
        blaming.chunks = Chunks::default();
    }
    (blaming.text, blaming.version) = (text, version);
    blaming.said = None;
    blaming.outdated = false;
    read_in(cx, b, what, contents);
}

fn shown_in_focus(ed: &Editor, b: BufferId) -> (u32, u32) {
    ed.focused_frame()
        .and_then(|frame| ed.focused_view(frame))
        .and_then(|v| ed.views.get(v))
        .filter(|v| v.buffer == b)
        .and_then(|v| v.visible)
        .map_or((0, 49), |v| (v.first_line, v.last_line))
}

async fn read(
    core: &AsyncCx,
    b: BufferId,
    repo: &RepoHandle,
    file: &RepoPath,
    args: Vec<String>,
    contents: Option<Bytes>,
) -> CmdResult {
    let kind = core
        .update(|cx| blaming(cx.editor(), b).map(|blaming| blaming.how.kind))?
        .ok_or(CmdError::Cancelled)?;
    let mut shorts = Shorts::new();
    let wake = Arc::new(Notify::new());
    let woken = Arc::clone(&wake);
    let (sink, source) =
        batch_channel::<BlameBatch>(BatchLimits::ITEMS, Arc::new(move || woken.notify_one()));
    let cancel = CancelToken::detached();
    let mut query = BlameQuery::new(file.clone(), args);
    if let Some(contents) = contents {
        query = query.with_contents(contents);
    }
    let handle = repo.stream(query, sink, cancel.clone());
    let _stop = StopOnDrop(cancel);
    loop {
        while let Some(batch) = source.take() {
            if kind == Kind::Removal {
                shorten(repo, &batch.0, &mut shorts).await?;
            }
            let applied = core.update(|cx| {
                let ed = cx.editor();
                let Some(blaming) = blaming_mut(ed, b) else {
                    return false;
                };
                let Some(pending) = &mut blaming.pending else {
                    return false;
                };
                let changed: Vec<Range<u32>> = batch
                    .0
                    .iter()
                    .flat_map(|c| moved(Chunk::of(c, kind, &shorts), &pending.edits))
                    .inspect(|c| {
                        let lines = c.first..c.first + c.lines;
                        if let Some((_, reply)) = pending.copy.take_if(|(line, _)| lines.contains(line)) {
                            let _ = reply.send(c.clone());
                        }
                    })
                    .map(|piece| blaming.chunks.add(piece))
                    .collect();
                let told = blaming
                    .pointed
                    .is_some_and(|(_, line)| changed.iter().any(|lines| lines.contains(&line)));
                if !blaming.how.echo {
                    redraw(ed, b, &merged(changed));
                }
                annotate(ed, b);
                if told {
                    tell(ed, b);
                }
                true
            })?;
            if !applied {
                return Err(CmdError::Cancelled);
            }
        }
        if source.is_finished() {
            break;
        }
        wake.notified().await;
    }
    handle.finished().await.map_err(sections::git_error)
}

async fn shorten(repo: &RepoHandle, chunks: &[BlameChunk], shorts: &mut Shorts) -> CmdResult {
    let mut wanted: Vec<&str> = chunks
        .iter()
        .filter_map(|c| c.previous.as_ref())
        .map(|(oid, _)| oid.as_str())
        .filter(|oid| !shorts.contains_key(*oid))
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    wanted.sort_unstable();
    wanted.dedup();
    let mut args = vec!["log", "--no-walk=unsorted", "--format=%H %h"];
    args.extend(wanted);
    args.push("--");
    let out = crate::menus::read_git(repo, &args).await?;
    for (oid, short) in out.lines().filter_map(|line| line.split_once(' ')) {
        shorts.insert(oid.to_owned(), Arc::from(short));
    }
    Ok(())
}

struct StopOnDrop(CancelToken);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn blaming(ed: &Editor, b: BufferId) -> Option<&Blaming> {
    ed.buffers.get(b)?.ext.get::<Blaming>()
}

/// The repository of `b` when it is blamed read-only; none in git-blame-line mode.
pub(crate) fn view_repo(ed: &Editor, b: BufferId) -> Option<&RepoHandle> {
    blaming(ed, b)
        .filter(|state| !state.how.echo)
        .map(|state| &state.repo)
}

/// Whether a blame read is pending in either mode. Repository discovery is tracked separately.
pub(crate) fn reading(ed: &Editor, b: BufferId) -> bool {
    blaming(ed, b).is_some_and(|state| state.pending.is_some())
}

fn blaming_mut(ed: &mut Editor, b: BufferId) -> Option<&mut Blaming> {
    ed.buffers.get_mut(b)?.ext.get_mut::<Blaming>()
}

/// `changed` must contain ordered, disjoint line ranges.
fn redraw(ed: &mut Editor, b: BufferId, changed: &[Range<u32>]) {
    let Some(ns) = ed.reg.namespaces.id(NAMESPACE) else {
        return;
    };
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let text = buffer.text().clone();
    let Some(blaming) = buffer.ext.get::<Blaming>() else {
        return;
    };
    let how = Drawn::of(blaming);
    let last = text.line_count().max(1);
    let parts: Vec<(Range<Pos>, Vec<Decoration>)> = changed
        .iter()
        .filter(|lines| lines.start < last)
        .map(|lines| {
            let end = lines.end.min(last);
            // Stop before the next line to keep the next chunk's heading.
            let within = text.line_range(lines.start).start..text.line_range(end - 1).end;
            let decos = blaming
                .chunks
                .0
                .range(lines.start..end)
                .flat_map(|(_, chunk)| bars(&text, chunk, how))
                .collect();
            (within, decos)
        })
        .collect();
    let decor = buffer.derived().decor;
    for (within, decos) in parts {
        decor.replace(ns, Some(within), decos);
    }
}

#[derive(Clone, Copy, Debug)]
struct Drawn {
    faces: BlameFaces,
    now: i64,
}

impl Drawn {
    fn of(blaming: &Blaming) -> Drawn {
        Drawn {
            faces: blaming.faces,
            now: log::wall(&*blaming.clock),
        }
    }
}

/// Keep runs visible above gutter marks and arrows (10), below warnings (20) and errors (30).
const BAR_PRIORITY: i16 = 15;

fn bars(text: &Text, chunk: &Chunk, how: Drawn) -> Vec<Decoration> {
    let [run, first] = BAR_MARKS;
    let face = how.faces.ages[chunk.age_step(how.now).min(AGES - 1)];
    let last = text.line_count().min(chunk.first + chunk.lines);
    (chunk.first..last)
        .map(|line| {
            let at = text.line_range(line).start;
            Decoration {
                range: at..at,
                kind: DecorKind::Fringe {
                    side: FringeSide::Left,
                    item: FringeItem {
                        bitmap: if line == chunk.first { first } else { run },
                        face,
                        priority: BAR_PRIORITY,
                    },
                },
                priority: 0,
                scope: DecorScope::Buffer,
                gravity: (Gravity::Left, Gravity::Left),
                evaporate: false,
                data: None,
            }
        })
        .collect()
}

fn stop(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    end_lookup(ed, b);
    let Some(blaming) = ed
        .buffers
        .get_mut(b)
        .and_then(|buffer| buffer.ext.remove::<Blaming>())
    else {
        return;
    };
    if !blaming.how.echo || blaming.pending.is_some() {
        sections::update_mode_line(ed, b);
    }
    let namespaces = [NAMESPACE, ANNOTATION_NAMESPACE].map(|name| ed.reg.namespaces.id(name));
    ed.flush(b);
    if !blaming.how.echo
        && let Some(buffer) = ed.buffers.get_mut(b)
    {
        buffer.ext.remove::<OnHover>();
        for ns in namespaces.into_iter().flatten() {
            buffer.derived().decor.replace(ns, None, Vec::new());
        }
        if !blaming.read_only {
            buffer.flags.remove(BufferFlags::READ_ONLY);
        }
    }
    if let Some(mode) = ned_core::mode::named(cx.editor(), mode_of(blaming.how)) {
        let _ = activate::set_minor(cx, b, mode, false, HookErrors::default());
    }
    if !blaming.how.echo
        && let Some(state) = blaming.state
    {
        let _ = ned_core::modal::enter(cx, b, state);
    }
}

fn mode_of(how: How) -> &'static str {
    if how.echo { BLAME_LINE_MODE } else { BLAME_MODE }
}

impl Blaming {
    fn switches(&self) -> &[Arc<str>] {
        // Reverse blame keeps its revision after the menu switches.
        self.args
            .split(|a| &**a == "--reverse")
            .next()
            .unwrap_or_default()
    }
}

pub(crate) async fn menu(core: AsyncCx, inv: Invocation) -> CmdResult {
    let live = core.read(|r| blaming(r.editor(), inv.buffer).map(|b| b.switches().to_vec()))?;
    match live {
        Some(args) => crate::commit::open_menu_with(core, BLAME_MENU, args).await,
        None => crate::commit::open_menu(core, BLAME_MENU).await,
    }
}

async fn toggle(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    if core.read(|r| blaming(r.editor(), inv.buffer).is_some_and(|b| !b.how.echo))? {
        core.update(|cx| stop(cx, inv.buffer))?;
        return Ok(());
    }
    blame_file(&core, inv, How::ADDITION).await
}

struct LineLookup {
    /// None reads the saved default once the mode hook releases the editor.
    args: Option<Vec<Arc<str>>>,
    task: TaskHandle,
    notice: Option<(FrameId, Arc<str>)>,
}

/// A newer echo message must survive cancellation.
fn end_lookup(ed: &mut Editor, b: BufferId) {
    if let Some(lookup) = ed
        .buffers
        .get_mut(b)
        .and_then(|buf| buf.ext.remove::<LineLookup>())
    {
        set_process(ed, b, Vec::new());
        if let Some((id, text)) = &lookup.notice
            && let Some(frame) = ed.frames.get_mut(*id)
        {
            frame.echo.message.take_if(|msg| Arc::ptr_eq(msg, text));
        }
    }
}

impl Drop for LineLookup {
    fn drop(&mut self) {
        self.task.cancel();
    }
}

fn line_mode(cx: &mut Cx<'_>, b: BufferId, on: bool) -> CmdResult {
    let id = ned_core::mode::named(cx.editor(), BLAME_LINE_MODE)
        .ok_or_else(|| CmdError::user("The git-blame-line mode is not defined"))?;
    activate::set_minor(cx, b, id, on, HookErrors::Report)?;
    Ok(())
}

fn toggle_line(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let buffer = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?;
    if buffer.kind != BufferKind::File || buffer.file.is_none() {
        return Err(CmdError::user("Blame line requires a file buffer"));
    }
    let on = ed
        .reg
        .modes
        .id(BLAME_LINE_MODE)
        .is_some_and(|id| buffer.minors.contains(&id));
    if !on && buffer.ext.get::<LineLookup>().is_some() {
        end_lookup(ed, inv.buffer);
        return Ok(());
    }
    line_mode(cx, inv.buffer, !on)
}

/// The globalized mode accepts a file once its asynchronous repository lookup has finished.
fn line_globalize(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Bool(false));
    };
    if !opt(cx.editor(), BLAME_LINE, b, ViewId::default()) {
        return Ok(Value::Bool(false));
    }
    let Some(buf) = cx
        .editor()
        .buffers
        .get(b)
        .filter(|buf| buf.kind == BufferKind::File)
    else {
        return Ok(Value::Bool(false));
    };
    if buf.ext.get::<Blaming>().is_some_and(|state| state.how.echo) {
        return Ok(Value::Bool(true));
    }
    let known = buf
        .ext
        .get::<sections::WorktreeFile>()
        .is_some_and(|source| buf.file.as_ref().is_some_and(|f| f.path == source.path));
    lookup_line(cx, b, true, None)?;
    Ok(Value::Bool(known))
}

fn enable_line(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer)
        && !blaming(cx.editor(), b).is_some_and(|state| state.how.echo)
    {
        let switches = cx
            .core()
            .invocation()
            .as_ref()
            .and_then(crate::menus::git_call)
            .map(|call| {
                if &*call.name == BLAME_MENU {
                    call.args.clone()
                } else {
                    default_args()
                }
            });
        lookup_line(cx, b, false, switches)?;
    }
    Ok(Value::Nil)
}

fn disable_line(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer) {
        end_lookup(cx.editor(), b);
        if blaming(cx.editor(), b).is_some_and(|state| state.how.echo) {
            stop(cx, b);
        }
    }
    Ok(Value::Nil)
}

fn start_line(
    cx: &mut Cx<'_>,
    b: BufferId,
    source: sections::WorktreeFile,
    args: &[Arc<str>],
    automatic: bool,
) -> CmdResult {
    let ed = cx.editor();
    ed.flush(b);
    let Some(buf) = ed
        .buffers
        .get(b)
        .filter(|buf| buf.file.as_ref().is_some_and(|f| f.path == source.path))
    else {
        return Ok(());
    };
    let view = ed
        .focused_frame()
        .and_then(|frame| ed.focused_view(frame))
        .filter(|&v| ed.views.get(v).is_some_and(|v| v.buffer == b));
    let what = BlameRead::new(args, buf.text().line_count(), shown_in_focus(ed, b));
    let repo = source.repo.clone();
    let file = source.name.clone();
    if let Some(buf) = ed.buffers.get_mut(b) {
        buf.ext.insert(source);
    }
    start(
        cx,
        b,
        view,
        repo,
        file,
        what,
        How {
            kind: Kind::Addition,
            echo: true,
        },
    )?;
    if !automatic
        && let Some(view) = view
        && let Some(frame) = cx.editor().frame_showing(view)
    {
        let hint = ned_core::keymap::describe::KeyNames::here(cx.editor())
            .substitute(r"Reading git blame (\[blame.line_toggle] to stop)")
            .into_owned();
        echo::flash(cx.editor(), frame, &hint);
        let shown = cx.editor().frames.get(frame).and_then(|f| f.echo.message.clone());
        let notice = shown.map(|echo| WorkNotice::shown(cx, echo));
        if let Some(blaming) = blaming_mut(cx.editor(), b) {
            blaming.notice = notice;
        }
    }
    Ok(())
}

fn lookup_progress(ed: &mut Editor, b: BufferId, automatic: bool) -> Option<(FrameId, Arc<str>)> {
    set_running_process(ed, b, vec![Span::new(" git blame", &[])]);
    if automatic {
        return None;
    }
    let key = ned_core::keymap::describe::KeyNames::new(ed, b).key("blame.line_toggle");
    let message: Arc<str> = format!("Finding repository for git blame ({key} to stop)").into();
    let id = ed.focused_frame()?;
    if ed.views.get(ed.focused_view(id)?)?.buffer != b {
        return None;
    }
    ed.frames.get_mut(id)?.echo.message = Some(Arc::clone(&message));
    Some((id, message))
}

fn lookup_line(cx: &mut Cx<'_>, b: BufferId, automatic: bool, args: Option<Vec<Arc<str>>>) -> CmdResult {
    let ed = cx.editor();
    let Some(buf) = ed.buffers.get(b) else {
        return Ok(());
    };
    let Some(path) = buf
        .file
        .as_ref()
        .map(|f| f.path.clone())
        .filter(|_| buf.kind == BufferKind::File)
    else {
        if !automatic {
            line_mode(cx, b, false)?;
            return Err(CmdError::user("Blame line requires a file buffer"));
        }
        return Ok(());
    };
    if buf.ext.get::<LineLookup>().is_some() {
        return Ok(());
    }
    let known = buf
        .ext
        .get::<sections::WorktreeFile>()
        .filter(|source| source.path == path)
        .cloned();
    let notice = known
        .is_none()
        .then(|| lookup_progress(ed, b, automatic))
        .flatten();
    let switches = args.clone();
    let task = cx.spawn(TaskScope::Detached, "blame-line", move |core| {
        Box::pin(async move {
            // Loading the Lua definition needs an unborrowed editor, even on the first file visit.
            let switches = match switches {
                Some(args) => Ok(args),
                None => crate::commit::menu_default(&core, BLAME_MENU, None)
                    .map(|a| a.unwrap_or_else(default_args)),
            };
            let source = match known {
                Some(source) => Ok(Some(source)),
                None => sections::worktree_file(&core, path).await,
            };
            let _ = core.update(|cx| end_lookup(cx.editor(), b));
            let result = source.and_then(|source| {
                let Some(source) = source else {
                    return if automatic {
                        Ok(())
                    } else {
                        Err(CmdError::user("File is outside a Git repository"))
                    };
                };
                let switches = switches?;
                core.update(|cx| start_line(cx, b, source, &switches, automatic))?
            });
            if let Err(err) = result {
                let _ = core.update(|cx| {
                    let _ = line_mode(cx, b, false);
                    if automatic {
                        cx.editor().messages.push(format!("blame line: {err}"));
                    } else {
                        cx.editor().report_error("blame line", &err);
                    }
                });
            }
        })
    });
    if let Some(buf) = cx.editor().buffers.get_mut(b) {
        buf.ext.insert(LineLookup { args, task, notice });
    }
    Ok(())
}

async fn blame_file(core: &AsyncCx, mut inv: Invocation, how: How) -> CmdResult {
    let args = crate::commit::menu_value(core, &inv, BLAME_MENU)?.unwrap_or_else(default_args);
    let repo = diff_buffer::repo_here(core, &inv).await?;
    if core.read(|r| sections::ui_buffer(r.editor(), inv.buffer).is_some())? {
        let file = crate::pickers::read_tracked_file(core, &inv, &repo, "Blame file").await?;
        let path = file.under(&repo.paths().worktree);
        inv.buffer = ned_core::files::visit::find(core, inv.view, &path, &inv.cancel).await?;
    }
    let b = inv.buffer;
    let (path, modified, lines, shown) = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let buffer = ed.buffers.get(b)?;
            let path: PathBuf = buffer.file.as_ref()?.path.clone();
            let (lines, shown) = shown_lines(ed, &inv)?;
            Some((path, buffer.modified(), lines, shown))
        })?
        .ok_or_else(|| CmdError::user("Buffer isn't visiting a file"))?;
    if modified {
        return Err(CmdError::user("Save the buffer before blaming it"));
    }
    let file = diff_buffer::repo_path(&repo, &path)?;
    let what = BlameRead::new(&args, lines, shown);
    core.update(|cx| start(cx, inv.buffer, Some(inv.view), repo, file, what, how))?
}

async fn removal(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    blame_blob(&core, &inv, Kind::Removal).await
}

async fn reverse(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    blame_blob(&core, &inv, Kind::Final).await
}

async fn blame_blob(core: &AsyncCx, inv: &Invocation, kind: Kind) -> CmdResult {
    if core.read(|r| revision::blob_request(r.editor(), inv.buffer) == Some(revision::INDEX))? {
        return Err(CmdError::user("Only committed blobs can be blamed in reverse"));
    }
    let (repo, file, rev) = crate::side_by_side::blob_of(core, inv.buffer)
        .await?
        .ok_or_else(|| CmdError::user("Only blob buffers can be blamed in reverse"))?;
    let (lines, shown) = core
        .update(|cx| {
            cx.editor().flush(inv.buffer);
            shown_lines(cx.editor(), inv)
        })?
        .ok_or(CmdError::Cancelled)?;
    let mut args = crate::commit::menu_value(core, inv, BLAME_MENU)?.unwrap_or_else(default_args);
    args.extend([Arc::from("--reverse"), Arc::from(rev.as_str())]);
    let what = BlameRead::new(&args, lines, shown);
    let how = How { kind, echo: false };
    core.update(|cx| start(cx, inv.buffer, Some(inv.view), repo, file, what, how))?
}

fn shown_lines(ed: &Editor, inv: &Invocation) -> Option<(u32, (u32, u32))> {
    let text = ed.buffers.get(inv.buffer)?.text();
    let view = ed.views.get(inv.view)?;
    // Before the first draw there is no visible range. Start near point.
    let shown = view.visible.map_or_else(
        || {
            let line = text.line_of(view.sels.primary().head);
            (line, line + 50)
        },
        |v| (v.first_line, v.last_line),
    );
    Some((text.line_count(), shown))
}

fn point_line(ed: &Editor, view: ViewId, b: BufferId) -> Option<u32> {
    let view = ed.views.get(view).filter(|view| view.buffer == b)?;
    Some(ed.buffers.get(b)?.text().line_of(view.sels.primary().head))
}

fn on_command_post(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        reread_outdated(cx, *b);
        let ed = cx.editor();
        if let Some(view) = ed.focused_frame().and_then(|frame| ed.focused_view(frame)) {
            follow_point(ed, *b, view);
        }
    }
    Ok(Value::Nil)
}

fn reread_outdated(cx: &mut Cx<'_>, b: BufferId) {
    if blaming(cx.editor(), b).is_some_and(|blaming| blaming.outdated) {
        reread(cx, b);
    }
}

/// A rename can cross worktrees, even during the initial repository lookup.
fn on_renamed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let Some(buffer) = cx.editor().buffers.get_mut(b) else {
        return Ok(Value::Nil);
    };
    buffer.ext.remove::<sections::WorktreeFile>();
    let switches = if let Some(lookup) = buffer.ext.get::<LineLookup>() {
        Some(lookup.args.clone())
    } else if let Some(state) = buffer.ext.get::<Blaming>() {
        state.how.echo.then(|| Some(state.args.clone()))
    } else {
        return Ok(Value::Nil);
    };
    stop(cx, b);
    if let Some(switches) = switches {
        line_mode(cx, b, false)?;
        lookup_line(cx, b, true, switches)?;
    }
    Ok(Value::Nil)
}

/// After a checkout or pull, the edit history can't tell us which commits supplied the new lines.
fn on_reverted(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let version = ed.buffers.get(*b).map(|buffer| buffer.version());
    // Reverting can restart blame on this text before the event arrives.
    let reading = blaming(ed, *b).is_some_and(|blaming| {
        blaming.pending.as_ref().is_some_and(|p| p.edits.is_empty()) && Some(blaming.version) == version
    });
    if !reading {
        reread_when_shown(cx, *b);
    }
    Ok(Value::Nil)
}

fn on_selection_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let [
        Value::Handle(Handle::Buffer(b)),
        Value::Handle(Handle::View(view)),
        ..,
    ] = args
    {
        reread_outdated(cx, *b);
        follow_point(cx.editor(), *b, *view);
    }
    Ok(Value::Nil)
}

/// Restoring a layout can create a new view without switching its buffer.
fn on_shown(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer)
        && blaming(cx.editor(), b).is_some_and(|state| state.outdated)
    {
        return on_selection_changed(cx, args);
    }
    Ok(Value::Nil)
}

fn on_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let mut moved = None;
    let mut restored = false;
    // Each event carries one buffer's edits in order, so one redraw covers them all.
    for change in args.iter().filter_map(|arg| match arg {
        Value::Handle(Handle::Payload(payload)) => payload.downcast_ref::<BufferChange>(),
        _ => None,
    }) {
        if move_chunks(cx, change) {
            moved = Some(change.buffer);
            restored |= change.history_navigation;
        }
    }
    if let Some(b) = moved {
        if restored && blaming(cx.editor(), b).is_some_and(|state| state.how.echo) {
            reread_when_shown(cx, b);
        } else {
            after_edit(cx.editor(), b);
        }
    }
    Ok(Value::Nil)
}

/// Changes made before blame started are already in its text.
fn move_chunks(cx: &mut Cx<'_>, change: &BufferChange) -> bool {
    let b = change.buffer;
    let ed = cx.editor();
    let Some(state) = blaming(ed, b) else {
        return false;
    };
    if change.version <= state.version {
        return false;
    }
    if let Some(form) = state.pending.as_ref().and_then(|p| p.disk) {
        // A save could let Git see this edit too. Restart once with the text before it.
        let what = BlameRead::new(&state.args, state.text.line_count(), shown_in_focus(ed, b));
        let contents = (state.text.clone(), form);
        read_in(cx, b, what, Some(contents));
    }
    let Some(buffer) = cx.editor().buffers.get_mut(b) else {
        return false;
    };
    let (text, version) = (buffer.text().clone(), buffer.version());
    let Some(blaming) = buffer.ext.get_mut::<Blaming>() else {
        return false;
    };
    if change.version != blaming.version.next() || change.changes.len_before() != blaming.text.len() {
        // A missed edit invalidates the splice coordinates.
        (blaming.text, blaming.version) = (text, version);
        return false;
    }
    let mut after = blaming.text.clone();
    change.changes.apply(&mut after);
    let splices = splices(&blaming.text, &after, &change.changes);
    for &splice in &splices {
        blaming.chunks.splice(splice, &blaming.file);
    }
    if let Some(pending) = &mut blaming.pending {
        // Incoming chunks will be in the new line coordinates.
        pending.copy = None;
        pending.edits.extend(&splices);
    }
    (blaming.text, blaming.version) = (after, change.version);
    !splices.is_empty()
}

/// The text may have moved under a stationary pointer.
fn after_edit(ed: &mut Editor, b: BufferId) {
    let Some(blaming) = blaming_mut(ed, b) else {
        return;
    };
    blaming.hovered = None;
    if blaming.how.echo {
        blaming.said = None;
    }
    let (echo, lines, view) = (
        blaming.how.echo,
        blaming.text.line_count(),
        blaming.pointed.map(|(view, _)| view),
    );
    if !echo {
        redraw(ed, b, std::slice::from_ref(&(0..lines)));
    }
    if let Some(view) = view {
        let line = point_line(ed, view, b);
        if let Some(blaming) = blaming_mut(ed, b) {
            blaming.pointed = line.map(|line| (view, line));
        }
    }
    annotate(ed, b);
    tell(ed, b);
}

fn follow_point(ed: &mut Editor, b: BufferId, view: ViewId) {
    if blaming(ed, b).is_some_and(|state| state.how.echo)
        && ed.focused_frame().and_then(|frame| ed.focused_view(frame)) != Some(view)
    {
        return;
    }
    ed.flush(b);
    let Some(line) = point_line(ed, view, b) else {
        return;
    };
    let Some(blaming) = blaming_mut(ed, b) else {
        return;
    };
    if blaming.pointed == Some((view, line)) {
        return;
    }
    blaming.pointed = Some((view, line));
    blaming.said = None;
    annotate(ed, b);
    tell(ed, b);
}

fn tell(ed: &mut Editor, b: BufferId) {
    let Some(blaming) = blaming(ed, b) else {
        return;
    };
    let now = log::wall(&*blaming.clock);
    let Some((view, line)) = blaming.pointed else {
        return;
    };
    if ed.focused_frame().and_then(|frame| ed.focused_view(frame)) != Some(view)
        || ed.views.get(view).is_none_or(|v| v.buffer != b)
    {
        return;
    }
    let Some(chunk) = blaming.chunks.at(line) else {
        return;
    };
    let named = chunk.annotation(now);
    let unfit = if blaming.how.echo {
        Some(if chunk.uncommitted() {
            named
        } else {
            format!("{}  {named}", crate::status::short_oid(&chunk.oid))
        })
    } else {
        (!fits(ed, view, line, &named)).then_some(named)
    };
    let Some(blaming) = blaming_mut(ed, b) else {
        return;
    };
    if blaming.said == unfit {
        return;
    }
    blaming.said.clone_from(&unfit);
    if let Some(named) = unfit
        && let Some(frame) = ed.frame_showing(view)
    {
        // Moving through lines shouldn't fill Messages with blame annotations.
        echo::flash(ed, frame, &named);
    }
}

/// End-of-line text never wraps. An edge-aligned decoration leaves no room after it.
fn fits(ed: &mut Editor, view: ViewId, line: u32, named: &str) -> bool {
    let Some(b) = ed.views.get(view).map(|v| v.buffer) else {
        return true;
    };
    let own = ed.reg.namespaces.id(ANNOTATION_NAMESPACE);
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return true;
    };
    let range = buffer.text().line_range(line);
    let filter = DecorFilter {
        view: Some(view),
        ..DecorFilter::default()
    };
    let mut before = Some(0);
    for (at, ns, deco) in buffer.derived().decor.query(range.start..range.end + 1, &filter) {
        if Some(ns) == own || at.start < range.start || deco.priority >= ANNOTATION_PRIORITY {
            continue;
        }
        before = match &deco.kind {
            DecorKind::Eol {
                text,
                style: EolStyle::Trailing { gap },
            } => before.map(|cells| cells + u32::from(*gap) + width(&text.text)),
            DecorKind::Eol { .. } => None,
            _ => before,
        };
    }
    let Some(before) = before else {
        return false;
    };
    let width = width(named);
    with_layout(ed, view, |layout, doc| {
        let (_, x) = layout.locate_logical(doc, range.end);
        let used = x.saturating_sub(layout.hscroll()) + before;
        used + u32::from(ANNOTATION_GAP) + width <= layout.text_cols()
    })
    .unwrap_or(true)
}

fn width(text: &str) -> u32 {
    u32::try_from(cells(text)).unwrap_or(u32::MAX)
}

pub(crate) fn commit_of_line(ed: &Editor, b: BufferId, pos: Pos) -> Option<Arc<str>> {
    let (chunk, _) = current_chunk(ed, b, pos).ok()?;
    (!chunk.uncommitted()).then(|| Arc::clone(&chunk.oid))
}

fn chunk_at(ed: &mut Editor, inv: &Invocation) -> Result<(Chunk, RepoHandle), CmdError> {
    ed.flush(inv.buffer);
    let view = ed
        .views
        .get(inv.view)
        .ok_or_else(|| CmdError::user("No window"))?;
    let (chunk, repo) = current_chunk(ed, view.buffer, view.sels.primary().head)?;
    Ok((chunk.clone(), repo.clone()))
}

fn current_chunk(ed: &Editor, b: BufferId, pos: Pos) -> Result<(&Chunk, &RepoHandle), CmdError> {
    let blaming = blaming(ed, b).ok_or_else(|| CmdError::user("Not blaming this buffer"))?;
    let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
    // Buffer changes and renames are delivered after the whole input batch.
    if blaming.version != buffer.version()
        || blaming.outdated
        || blaming.path.as_ref() != buffer.file.as_ref().map(|f| &f.path)
    {
        return Err(CmdError::user("Blame is out of date"));
    }
    let line = buffer.text().line_of(pos);
    let chunk = blaming
        .chunks
        .at(line)
        .ok_or_else(|| CmdError::user("No chunk at point"))?;
    Ok((chunk, &blaming.repo))
}

fn step(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let view = ed
        .views
        .get(inv.view)
        .ok_or_else(|| CmdError::user("No window"))?;
    let b = view.buffer;
    let blaming = blaming(ed, b).ok_or_else(|| CmdError::user("Not blaming this buffer"))?;
    let text = ed
        .buffers
        .get(b)
        .ok_or_else(|| CmdError::user("No buffer"))?
        .text();
    let line = text.line_of(view.sels.primary().head);
    let chunks = &blaming.chunks.0;
    // Backwards skips the chunk point is in (or the last one before it).
    let target = if forward {
        chunks.range(line + 1..).next()
    } else {
        chunks.range(..=line).nth_back(1)
    }
    .map(|(_, chunk)| chunk);
    let chunk = target.cloned().ok_or_else(|| {
        CmdError::user(if forward {
            "No next chunk"
        } else {
            "No previous chunk"
        })
    })?;
    let at = text.line_range(chunk.first).start;
    let view = cx
        .editor()
        .views
        .get_mut(inv.view)
        .ok_or_else(|| CmdError::user("No window"))?;
    let primary = view.sels.primary_index();
    view.sels.set(primary, Selection::at(at));
    Ok(())
}

fn next_chunk(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    step(cx, inv, true)
}

fn previous_chunk(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    step(cx, inv, false)
}

fn copy_at(cx: &mut Cx<'_>, inv: &Invocation) -> Result<(RepoHandle, oneshot::Receiver<Chunk>), CmdError> {
    let b = inv.buffer;
    cx.editor().flush(b);
    let line = point_line(cx.editor(), inv.view, b).ok_or(CmdError::Cancelled)?;
    if let Some(call) = crate::menus::git_call(inv).filter(|c| &*c.name == BLAME_MENU)
        && let Some(state) = blaming_mut(cx.editor(), b)
        && state.switches() != call.args.as_slice()
    {
        let end = state.switches().len();
        state.args.splice(..end, call.args.iter().cloned());
        // No command may use chunks computed with the previous switches.
        state.chunks = Chunks::default();
        reread(cx, b);
    }
    let (reply, ready) = oneshot::channel();
    if let Some(state) = blaming_mut(cx.editor(), b)
        && state.chunks.at(line).is_none()
        && let Some(pending) = &mut state.pending
    {
        pending.copy = Some((line, reply));
        return Ok((state.repo.clone(), ready));
    }
    let (chunk, repo) = chunk_at(cx.editor(), inv)?;
    let _ = reply.send(chunk);
    Ok((repo, ready))
}

async fn copy_hash(core: AsyncCx, inv: Invocation, short: bool) -> CmdResult {
    let request = core.update(|cx| CopyRequest::begin(cx.editor()))?;
    let (repo, ready) = core.update(|cx| copy_at(cx, &inv))??;
    let _input = core.open_lane();
    let Ok(chunk) = ned_core::command::cancellable(&inv.cancel, ready).await? else {
        return Ok(());
    };
    if !core.read(|r| request.current(r.editor()))? {
        return Ok(());
    }
    if chunk.uncommitted() {
        return Err(CmdError::user("These lines are not committed yet"));
    }
    let hash = sections::commit_hash(&repo, &chunk.oid, short, &inv.cancel).await?;
    core.update(|cx| {
        if request.current(cx.editor()) {
            sections::copy_echoed(cx, hash);
        }
    })?;
    Ok(())
}

fn show(cx: &mut Cx<'_>, inv: &Invocation, limited: bool) -> CmdResult {
    let (chunk, repo) = chunk_at(cx.editor(), inv)?;
    if chunk.uncommitted() {
        return Err(CmdError::user("These lines are not committed yet"));
    }
    let files: Arc<[RepoPath]> = if limited {
        Arc::from([chunk.filename])
    } else {
        Arc::from([])
    };
    let rev = Rev {
        rev: chunk.oid,
        files,
    };
    revision::open_revision(cx, &repo, rev, Visit::Other).map(drop)
}

fn visit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    show(cx, inv, true)
}

fn show_commit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    show(cx, inv, false)
}

fn quit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    stop(cx, inv.buffer);
    Ok(())
}

fn on_hover(cx: &mut Cx<'_>, b: BufferId, over: Option<(ViewId, Pos)>) {
    let ed = cx.editor();
    let Some(text) = ed.buffers.get(b).map(|buffer| buffer.text().clone()) else {
        return;
    };
    let hovered = over.map(|(view, at)| (view, text.line_of(at)));
    let Some(blaming) = blaming_mut(ed, b) else {
        return;
    };
    if blaming.hovered != hovered {
        blaming.hovered = hovered;
        annotate(ed, b);
    }
}

fn annotate(ed: &mut Editor, b: BufferId) {
    let Some(ns) = ed.reg.namespaces.id(ANNOTATION_NAMESPACE) else {
        return;
    };
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let text = buffer.text().clone();
    let Some(blaming) = buffer.ext.get::<Blaming>() else {
        return;
    };
    if blaming.how.echo {
        return;
    }
    let now = log::wall(&*blaming.clock);
    let hovered = blaming
        .hovered
        .filter(|&hovered| Some(hovered) != blaming.pointed);
    let decos: Vec<Decoration> = [blaming.pointed, hovered]
        .into_iter()
        .flatten()
        .filter(|&(_, line)| line < text.line_count())
        .filter_map(|(view, line)| {
            let chunk = blaming.chunks.at(line)?;
            let end = text.line_range(line).end;
            Some(Decoration {
                range: end..end,
                kind: DecorKind::Eol {
                    text: StyledText::plain(&chunk.annotation(now), Some(blaming.faces.annotation)),
                    style: EolStyle::Trailing { gap: ANNOTATION_GAP },
                },
                priority: ANNOTATION_PRIORITY,
                scope: DecorScope::View(view),
                gravity: (Gravity::Left, Gravity::Left),
                evaporate: false,
                data: None,
            })
        })
        .collect();
    buffer.derived().decor.replace(ns, None, decos);
}

pub fn is_blaming(ed: &Editor, b: BufferId) -> bool {
    blaming(ed, b).is_some()
}

/// The lines blamed so far in `b` and their commits: (first line from 0, count, hash), by line.
pub fn chunks(ed: &Editor, b: BufferId) -> Vec<(u32, u32, Arc<str>)> {
    blaming(ed, b).map_or_else(Vec::new, |blaming| {
        blaming
            .chunks
            .iter()
            .map(|c| (c.first, c.lines, Arc::clone(&c.oid)))
            .collect()
    })
}

type Hook = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let fg = |fg: &str| FaceSpec {
        fg: Some(ColorRef::Palette(Arc::from(fg))),
        ..FaceSpec::default()
    };
    let faces = BlameFaces {
        ages: std::array::from_fn(|step| {
            let colour = if step == 0 {
                "accent".to_owned()
            } else {
                format!("blame-age-{step}")
            };
            reg.face(&format!("git-blame-age-{step}"), fg(&colour))
        }),
        annotation: reg.face("git-blame-annotation", fg("fg-dim")),
    };
    reg.extension(faces);
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    ned_core::decor::namespace(reg.editor(), ANNOTATION_NAMESPACE);
    let plain = ned_core::mode::named(reg.editor(), "plain")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the plain mode is not defined")))?;
    let owner = reg.unit();
    install_options(reg)?;
    reg.mode(ModeDef {
        kind: ModeKind::Minor { global: false },
        parent: None,
        lighter: Some(Arc::from("Blame")),
        ..mode_def(
            BLAME_MODE,
            plain,
            owner,
            "Show blame annotations in a read-only file.",
        )
    })?;
    reg.mode(ModeDef {
        kind: ModeKind::Minor { global: false },
        parent: None,
        lighter: Some(Arc::from("Blame line")),
        globalize: Some(ModePredicate::Script(Callback::Rust(Rc::new(line_globalize)))),
        setup: Some(Callback::Rust(Rc::new(enable_line))),
        teardown: Some(Callback::Rust(Rc::new(disable_line))),
        ..mode_def(
            BLAME_LINE_MODE,
            plain,
            owner,
            "Show the current line's commit in the echo area.",
        )
    })?;
    let blames: [(&str, StaticPlace, &str, AsyncRun); 5] = [
        (
            "git.blame_toggle",
            StaticPlace::Anywhere,
            "Blame the visited file, or stop blaming it: who wrote these lines, and why? Age-coloured bars, \
             point's commit at the end of its line, and the blame keys; the buffer is read-only meanwhile. In \
             a Git buffer, the file prompt defaults to the file at point.",
            |core, inv, args| Box::pin(toggle(core, inv, args)),
        ),
        (
            "git.blame_removal",
            StaticPlace::Modes(&["git-old-version"]),
            "In a blob buffer (`git.find_file`): show for each line the commit that removed it.",
            |core, inv, args| Box::pin(removal(core, inv, args)),
        ),
        (
            "git.blame_reverse",
            StaticPlace::Modes(&["git-old-version"]),
            "In a blob buffer (`git.find_file`): show for each line the last commit in which it still \
             exists.",
            |core, inv, args| Box::pin(reverse(core, inv, args)),
        ),
        (
            "blame.copy_hash",
            StaticPlace::Modes(&[BLAME_MODE, BLAME_LINE_MODE]),
            "In a blamed buffer (`git.blame_toggle`) or git-blame-line mode (`blame.line_toggle`): copy the full \
             hash of the current line's commit and show it in the echo area.",
            |core, inv, _| Box::pin(copy_hash(core, inv, false)),
        ),
        (
            "git.blame_copy_short_hash",
            StaticPlace::Modes(&[BLAME_MODE]),
            "In a blamed buffer (`git.blame_toggle`): copy the short hash of the chunk's commit, as the log \
             shows it (`git.copy_short_hash`).",
            |core, inv, _| Box::pin(copy_hash(core, inv, true)),
        ),
    ];
    for (name, place, doc, run) in blames {
        reg.command(CommandDef::at(place, name, doc, Handler::Async(run)))?;
    }
    let follow: [(EventKind, Hook); 6] = [
        (EventKind::CommandPost, on_command_post),
        (EventKind::ViewSelectionChanged, on_selection_changed),
        (EventKind::ViewBufferChanged, on_selection_changed),
        (EventKind::ViewVisibleRange, on_shown),
        (EventKind::BufferChanged, on_changed),
        (
            EventKind::Feature(Arc::from(ned_core::files::revert::REVERTED)),
            on_reverted,
        ),
    ];
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::Feature(Arc::from(ned_core::files::visit::RENAMED)),
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(on_renamed)),
        owner: reg.unit(),
    });
    for mode in [BLAME_MODE, BLAME_LINE_MODE] {
        for (kind, hook) in follow.clone() {
            reg.on(Subscription {
                id: Default::default(),
                kind,
                priority: 0,
                scope: Scope::ModeNamed(Arc::from(mode)),
                once: false,
                is_async: false,
                callback: Callback::Rust(Rc::new(hook)),
                owner: reg.unit(),
            });
        }
    }
    let sync: [(&str, StaticPlace, &str, SyncRun); 6] = [
        (
            "blame.line_toggle",
            StaticPlace::Anywhere,
            "Show or hide the current line's commit in the echo area as you move in this file \
             (git-blame-line mode).",
            toggle_line,
        ),
        (
            "git.blame_next_chunk",
            StaticPlace::Modes(&[BLAME_MODE]),
            "In a blamed buffer (`git.blame_toggle`): move to the next blame chunk.",
            next_chunk,
        ),
        (
            "git.blame_previous_chunk",
            StaticPlace::Modes(&[BLAME_MODE]),
            "In a blamed buffer (`git.blame_toggle`): move to the previous blame chunk.",
            previous_chunk,
        ),
        (
            "git.blame_visit",
            StaticPlace::Modes(&[BLAME_MODE]),
            "In a blamed buffer (`git.blame_toggle`): show the chunk's commit, limited to the blamed file.",
            visit,
        ),
        (
            "git.blame_show_commit",
            StaticPlace::Modes(&[BLAME_MODE]),
            "In a blamed buffer (`git.blame_toggle`): show the chunk's whole commit.",
            show_commit,
        ),
        (
            "git.blame_quit",
            StaticPlace::Modes(&[BLAME_MODE]),
            "In a blamed buffer (`git.blame_toggle`): stop blaming the buffer.",
            quit,
        ),
    ];
    for (name, place, doc, run) in sync {
        reg.command(CommandDef::at(place, name, doc, Handler::Sync(run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(final_line: u32, lines: u32, oid: &str) -> BlameChunk {
        BlameChunk {
            oid: oid.to_owned(),
            orig_line: final_line,
            final_line,
            lines,
            filename: RepoPath::from("a.txt"),
            previous: None,
            commit: Arc::new(BlameCommit {
                author: "Research Bot".to_owned(),
                summary: "Initial commit".to_owned(),
                ..BlameCommit::default()
            }),
        }
    }

    fn lines(b: &Chunks) -> Vec<(u32, u32, &str)> {
        b.iter().map(|c| (c.first, c.lines, &*c.oid)).collect()
    }

    #[test]
    fn an_edit_moves_the_chunks_after_it_and_its_lines_are_not_committed_yet() {
        let file = RepoPath::from("a.txt");
        let mut b = Chunks::default();
        b.add(Chunk::of(&chunk(1, 3, "aaaa"), Kind::Addition, &Shorts::new()));
        b.add(Chunk::of(&chunk(4, 1, "bbbb"), Kind::Addition, &Shorts::new()));
        b.splice(
            Splice {
                at: 1,
                old: 1,
                new: 2,
            },
            &file,
        );
        assert_eq!(
            lines(&b),
            [
                (0, 1, "aaaa"),
                (1, 2, NOT_COMMITTED),
                (3, 1, "aaaa"),
                (4, 1, "bbbb")
            ]
        );
        b.splice(
            Splice {
                at: 2,
                old: 2,
                new: 0,
            },
            &file,
        );
        assert_eq!(lines(&b), [(0, 1, "aaaa"), (1, 1, NOT_COMMITTED), (2, 1, "bbbb")]);
    }

    #[test]
    fn editing_in_place_keeps_both_ends_and_reuses_uncommitted_lines() {
        let file = RepoPath::from("a.txt");
        let mut b = Chunks::default();
        b.add(Chunk::of(&chunk(1, 4, "aaaa"), Kind::Addition, &Shorts::new()));
        b.add(Chunk::of(&chunk(5, 1, "bbbb"), Kind::Addition, &Shorts::new()));
        b.splice(
            Splice {
                at: 1,
                old: 2,
                new: 2,
            },
            &file,
        );
        b.splice(
            Splice {
                at: 2,
                old: 1,
                new: 1,
            },
            &file,
        );
        assert_eq!(
            lines(&b),
            [
                (0, 1, "aaaa"),
                (1, 2, NOT_COMMITTED),
                (3, 1, "aaaa"),
                (4, 1, "bbbb")
            ]
        );
    }

    #[test]
    fn a_chunk_read_after_edits_is_moved_through_them() {
        let read = Chunk::of(&chunk(1, 4, "aaaa"), Kind::Addition, &Shorts::new());
        let pieces: Vec<(u32, u32)> = moved(
            read,
            &[Splice {
                at: 1,
                old: 0,
                new: 2,
            }],
        )
        .map(|c| (c.first, c.lines))
        .collect();
        assert_eq!(pieces, [(0, 1), (3, 3)], "the lines put in are not the chunk's");
    }

    #[test]
    fn an_edit_replaces_the_lines_it_changes_not_those_it_leaves_as_they_were() {
        let text = Text::from("fn a\nfn b\nfn c\n");
        let splices_of = |edits: &[(Range<Pos>, &str)]| {
            let mut builder = ChangeSet::builder(text.len());
            for (at, put) in edits {
                builder.replace(at.clone(), put);
            }
            let changes = builder.build();
            let mut after = text.clone();
            changes.apply(&mut after);
            splices(&text, &after, &changes)
        };
        let one = |at, old, new| vec![Splice { at, old, new }];
        assert_eq!(splices_of(&[(5..5, "x")]), one(1, 1, 1), "typed on line 1");
        assert_eq!(
            splices_of(&[(5..5, "new\n")]),
            one(1, 0, 1),
            "put in above line 1"
        );
        assert_eq!(
            splices_of(&[(9..9, "\nnew")]),
            one(2, 0, 1),
            "put in below line 1"
        );
        assert_eq!(splices_of(&[(5..10, "")]), one(1, 1, 0), "line 1 deleted");
        assert_eq!(
            splices_of(&[(0..0, "x\n"), (10..10, "y\n")]),
            [
                Splice {
                    at: 2,
                    old: 0,
                    new: 1
                },
                Splice {
                    at: 0,
                    old: 0,
                    new: 1
                }
            ],
            "the last edit first"
        );
    }
}
