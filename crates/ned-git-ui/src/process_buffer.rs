// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Per-worktree Git process logs. Clones and submodule transfers leave status actions
//! available while operations on the superproject can block them.

use std::collections::VecDeque;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::time::Duration;

use ned_base::{BufferId, CancelToken, ItemKey, Pos, Prio, ViewId};
use ned_complete::session::Choice;
use ned_complete::source::Candidate;
use ned_core::buffer::{BufferFlags, BufferSpec, kind};
use ned_core::command::Args;
use ned_core::command::args::cancellable;
use ned_core::editor::Affected;
use ned_core::keymap::describe::KeyNames;
use ned_core::list::index::Target;
use ned_core::mode::{ModeDef, activate};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::{SectionSpec, SectionState, SectionWriter, visibility};
use ned_core::view::view::with_layout;
use ned_core::{AsyncCx, BufferKind, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_git::cli::display::{command_label, result_name, words};
use ned_git::cli::{Activity, DIAGNOSTIC_MAX, GitOutput, Invocation as GitInvocation, OutputLog};
use ned_git::parse::progress::{ProgressEvent, parse_segment};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::repo::class::Classes;
use ned_git::{GitError, NetworkOp, RepoHandle, RepoSnapshot, Scopes, WriteOp, WriteOutcome};
use ned_layout::Top;
use ned_proc::OutputStream;
use ned_proc::output::shown::ShownText;
use ned_text::{HistoryPolicy, Selection};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use tokio::sync::{self, RwLock, watch};

use crate::sections::{self, Faces, GIT_MODE, GitView, mode_def};
use crate::{menus, status};

pub const PROCESS_MODE: &str = "git-command-log";

const LOG_MAX: usize = 32;

const OUTPUT_MAX: usize = 64 * 1024;

pub enum GitRun {
    Write(WriteOp),
    /// The caller supplies the stop token and shows its own notice.
    Stoppable(WriteOp, CancelToken),
    /// Read the selected messages before starting a single cancellable `git am`.
    Mail(GitInvocation, Vec<PathBuf>, CancelToken),
    /// The operation's classes select the Network or Write lane.
    /// `KillPolicy::git_write` skips TERM on Windows.
    Network(NetworkOp, CancelToken),
}

impl GitRun {
    fn invocation(&self) -> &GitInvocation {
        match self {
            GitRun::Write(op) | GitRun::Stoppable(op, _) => op.invocation(),
            GitRun::Mail(inv, ..) => inv,
            GitRun::Network(op, _) => op.invocation(),
        }
    }
}

#[derive(Clone, Debug)]
enum Exit {
    Running {
        /// Parallel refresh reads share a mode-line label but keep their own headings.
        heading: Arc<str>,
        label: Arc<str>,
        stop: CancelToken,
        blocking: Option<watch::Receiver<Activity>>,
        queued: bool,
        waiting: Option<WaitingHint>,
    },
    /// `None` if signalled or never started.
    Done(Option<i32>),
}

/// Renders clone the log, so entries share their output text.
#[derive(Clone, Debug)]
struct Entry {
    id: u64,
    args: Arc<str>,
    exit: Exit,
    /// Captured process output (up to [`OUTPUT_MAX`] bytes), or the full list from a refused check.
    output: Arc<str>,
    closing: Option<Arc<str>>,
}

impl Entry {
    fn ok(&self) -> bool {
        matches!(self.exit, Exit::Done(Some(0)))
    }
}

#[derive(Debug, Default)]
struct Log {
    entries: VecDeque<Entry>,
    next: u64,
}

impl Log {
    fn push(&mut self, mut entry: Entry) -> u64 {
        // Preserve running entries until they can record their exit.
        while self.entries.len() >= LOG_MAX {
            let Some(done) = self.entries.iter().position(|e| matches!(e.exit, Exit::Done(_))) else {
                break;
            };
            self.entries.remove(done);
        }
        let id = self.next;
        self.next += 1;
        entry.id = id;
        self.entries.push_back(entry);
        id
    }
}

#[derive(Default)]
struct Logs {
    repos: FxHashMap<PathBuf, Arc<Mutex<Log>>>,
}

fn log_of(ed: &mut Editor, repo: &RepoHandle) -> Arc<Mutex<Log>> {
    let logs = ed.ext.get_or_default::<Logs>();
    Arc::clone(logs.repos.entry(repo.paths().git_dir.clone()).or_default())
}

pub(super) fn record_failure(ed: &mut Editor, repo: &RepoHandle, operation: &str, output: String) {
    log_of(ed, repo).lock().push(Entry {
        id: 0,
        args: Arc::from(operation),
        exit: Exit::Done(Some(1)),
        output: output.into(),
        closing: None,
    });
    if let Some(b) = sections::find_view(ed, repo, PROCESS_MODE) {
        sections::request_render(ed, b);
    }
}

struct ProcessView {
    log: Arc<Mutex<Log>>,
    faces: Faces,
}

impl GitView for ProcessView {
    fn mode(&self) -> &str {
        PROCESS_MODE
    }

    fn scopes(&self) -> Scopes {
        Scopes::empty()
    }

    fn build(
        &self,
        _repo: &RepoHandle,
        _snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError> {
        self.write(w);
        Ok(())
    }

    fn rendered(&self, cx: &mut Cx<'_>, b: BufferId) {
        go_to_newest(cx.editor(), b);
    }
}

impl ProcessView {
    fn write(&self, w: &mut SectionWriter) {
        let entries: Vec<Entry> = self.log.lock().entries.iter().cloned().collect();
        self.write_entries(w, &entries);
    }

    fn write_entries(&self, w: &mut SectionWriter, entries: &[Entry]) {
        let newest = entries.last().map(|e| e.id);
        for entry in entries {
            let folded = entry.ok() && (entry.closing.is_none() || newest != Some(entry.id));
            let spec = SectionSpec::new("process", &entry.id.to_string()).hidden(folded);
            w.section_with(spec, |w| {
                let (code, face) = match entry.exit {
                    Exit::Running { queued: true, .. } => ("queued".to_owned(), None),
                    Exit::Running { .. } => ("run".to_owned(), None),
                    Exit::Done(Some(code)) => {
                        let face = if code == 0 {
                            self.faces.process_ok
                        } else {
                            self.faces.process_ng
                        };
                        (code.to_string(), Some(face))
                    }
                    Exit::Done(None) => ("?".to_owned(), Some(self.faces.process_ng)),
                };
                w.insert(&format!("{code:>3}"), face);
                match &entry.exit {
                    Exit::Running { heading, .. } => w.heading(&format!(" {heading}"), None),
                    Exit::Done(_) => w.heading(&format!(" git … {}", entry.args), None),
                };
                for line in entry.output.lines() {
                    w.line(line, None);
                }
                if let Exit::Running {
                    waiting: Some(hint), ..
                } = &entry.exit
                {
                    w.line(&format!("git {}", hint.detail), Some(self.faces.process_ng));
                }
                if let Some(closing) = &entry.closing {
                    w.line(closing, Some(self.faces.dimmed));
                }
                w.line("", None);
            });
        }
    }
}

struct GoToNewest(ViewId);

fn go_to_newest(ed: &mut Editor, b: BufferId) {
    let Some(GoToNewest(view)) = ed.buffers.get_mut(b).and_then(|buffer| buffer.ext.remove()) else {
        return;
    };
    let Some((item, range)) = newest(ed, b) else {
        return;
    };
    // Record the open state so a successful exit won't fold the command.
    let _ = visibility::set_hidden(ed, b, item, false);
    let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == b) else {
        return;
    };
    let primary = v.sels.primary_index();
    v.sels.set(primary, Selection::at(range.start));
    with_layout(ed, view, |layout, doc| {
        let heading = doc.text().line_of(range.start);
        // The range includes a trailing blank line.
        let whole = layout.top().block <= heading && layout.window_end(doc) + 1 >= range.end;
        if !whole {
            layout.set_top(Top::at(heading));
        }
    });
}

fn newest(ed: &Editor, b: BufferId) -> Option<(ItemKey, Range<Pos>)> {
    let buffer = ed.buffers.get(b)?;
    let state = buffer.ext.get::<SectionState>()?;
    let table = state.table();
    let node = table
        .get(0)?
        .children
        .iter()
        .copied()
        .rfind(|&n| table.get(n).is_some_and(|node| &*node.ty == "process"))?;
    let item = state.item_of(node)?;
    Some((item, buffer.items.range(item)?))
}

fn entry_at(ed: &Editor, b: BufferId, at: Pos) -> Option<u64> {
    let (_, section) = ned_core::section::section_at(ed, b, at)?;
    if &*section.ty == "process" {
        section.value.as_str()?.parse().ok()
    } else {
        None
    }
}

fn buffer(cx: &mut Cx<'_>, repo: &RepoHandle) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    if let Some(b) = sections::find_view(ed, repo, PROCESS_MODE) {
        return Ok(b);
    }
    let faces = Faces::of(ed).ok_or_else(|| CmdError::user("git is not set up"))?;
    let view = ProcessView {
        log: log_of(ed, repo),
        faces,
    };
    let name = format!("process: {}", status::repo_name(repo));
    sections::view_buffer(cx, repo, &name, Arc::new(view))
}

pub fn show(cx: &mut Cx<'_>, repo: &RepoHandle) -> Result<BufferId, CmdError> {
    let b = buffer(cx, repo)?;
    let log = log_of(cx.editor(), repo);
    sections::first_rows(cx, b, |w, faces| {
        let newest = log.lock().entries.back().cloned();
        ProcessView { log, faces }.write_entries(w, newest.as_slice());
    });
    let view = sections::show_other(cx, b, true)?;
    let ed = cx.editor();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(GoToNewest(view));
    }
    sections::request_render(ed, b);
    Ok(b)
}

/// Each worktree has its own index. An operation without a list of files needs the whole index.
#[derive(Default)]
struct IndexTurns(FxHashMap<PathBuf, Index>);

#[derive(Default)]
struct Index {
    all: Arc<RwLock<()>>,
    entries: FxHashMap<RepoPath, Weak<sync::Mutex<()>>>,
}

/// Held through the last Git command, even if its caller goes away.
pub(crate) enum IndexTurn {
    All {
        _guard: sync::OwnedRwLockWriteGuard<()>,
    },
    Entries {
        _index: sync::OwnedRwLockReadGuard<()>,
        _guards: Vec<sync::OwnedMutexGuard<()>>,
    },
}

/// Take the turn before reading any entry that the command will replace.
pub(crate) async fn index_turn(
    core: &AsyncCx,
    git_dir: &std::path::Path,
    paths: &[RepoPath],
    cancel: &CancelToken,
) -> Result<Rc<IndexTurn>, CmdError> {
    // Always lock in path order, including when a selection names a file more than once.
    let mut paths = paths.to_vec();
    paths.sort_unstable();
    paths.dedup();
    let (all, entries) = core.update(|cx| {
        let turns = &mut cx.editor().ext.get_or_default::<IndexTurns>().0;
        turns.retain(|_, index| Arc::strong_count(&index.all) > 1);
        let index = turns.entry(git_dir.to_owned()).or_default();
        index.entries.retain(|_, turn| turn.strong_count() > 0);
        let mut entries = Vec::with_capacity(paths.len());
        for path in paths {
            let slot = index.entries.entry(path).or_default();
            let lock = slot.upgrade().unwrap_or_default();
            *slot = Arc::downgrade(&lock);
            entries.push(lock);
        }
        (Arc::clone(&index.all), entries)
    })?;
    if entries.is_empty() {
        let guard = cancellable(cancel, all.write_owned()).await?;
        return Ok(Rc::new(IndexTurn::All { _guard: guard }));
    }
    let index = cancellable(cancel, all.read_owned()).await?;
    let mut guards = Vec::with_capacity(entries.len());
    for entry in entries {
        guards.push(cancellable(cancel, entry.lock_owned()).await?);
    }
    Ok(Rc::new(IndexTurn::Entries {
        _index: index,
        _guards: guards,
    }))
}

/// A user stop returns [`CmdError::Stopped`] so callers can distinguish it from a Git failure.
pub async fn run(core: &AsyncCx, repo: &RepoHandle, op: GitRun) -> Result<WriteOutcome, CmdError> {
    run_with_cause(core, repo, op).await.map_err(|err| err.error)
}

/// Recovery after a partial write needs the Git failure before it becomes an echo line.
pub(crate) struct RunError {
    pub error: CmdError,
    pub cause: Option<Box<GitError>>,
}

impl From<CmdError> for RunError {
    fn from(error: CmdError) -> Self {
        Self { error, cause: None }
    }
}

pub(crate) async fn run_with_cause(
    core: &AsyncCx,
    repo: &RepoHandle,
    op: GitRun,
) -> Result<WriteOutcome, RunError> {
    let classes = op.invocation().classes();
    let staging = classes == Classes::INDEX || classes == (Classes::INDEX | Classes::WORKTREE);
    let turn = match &op {
        GitRun::Write(write) if staging => {
            let cancel = core
                .invocation()
                .map_or_else(CancelToken::detached, |inv| inv.cancel);
            Some(index_turn(core, &repo.paths().git_dir, write.touched(), &cancel).await?)
        }
        _ => None,
    };
    run_inner(core, repo, op, turn).await
}

/// Comparison and gutter commands hold the same turn from the index read through the write.
pub(crate) async fn run_with_turn(
    core: &AsyncCx,
    repo: &RepoHandle,
    op: GitRun,
    turn: Option<Rc<IndexTurn>>,
) -> Result<WriteOutcome, CmdError> {
    run_inner(core, repo, op, turn).await.map_err(|err| err.error)
}

async fn run_inner(
    core: &AsyncCx,
    repo: &RepoHandle,
    op: GitRun,
    turn: Option<Rc<IndexTurn>>,
) -> Result<WriteOutcome, RunError> {
    let cancel = match &op {
        GitRun::Write(_) => CancelToken::detached(),
        GitRun::Stoppable(_, cancel) | GitRun::Network(_, cancel) | GitRun::Mail(_, _, cancel) => {
            cancel.clone()
        }
    };
    let caller = core.invocation();
    let (op, _interrupt) = match (op, &caller) {
        (GitRun::Write(write), Some(inv)) => (
            GitRun::Write(write.cancel_before_start(inv.cancel.clone())),
            core.keep_interruptible(&inv.cancel),
        ),
        (op, _) => (op, None),
    };
    let classes = op.invocation().classes();
    // A managed move refreshes reports after verifying the new checkout.
    let worktree = !op.invocation().moves_worktree()
        && op
            .invocation()
            .args()
            .first()
            .is_some_and(|arg| arg == "worktree");
    let paths = match &op {
        GitRun::Write(write) | GitRun::Stoppable(write, _) if !write.touched().is_empty() => Affected::Keys(
            write
                .touched()
                .iter()
                .map(|p| p.under(&repo.paths().worktree))
                .collect(),
        ),
        _ => Affected::All,
    };
    let (mut job, replacements) = core
        .update(|cx| {
            if let Some(inv) = caller {
                require_idle(cx.editor(), inv.buffer)?;
            }
            let blocks = !classes.contains(Classes::SUBMODULES);
            let mut job = LoggedJob::start(cx, Some(repo), op.invocation(), cancel.clone(), blocks)?;
            job.quiet = matches!(op, GitRun::Stoppable(..));
            if matches!(op, GitRun::Mail(..)) {
                job.publish(cx, "Reading patch files".into(), None);
                job.show_notice(cx, "Reading patch files");
            }
            let replacements = matches!(job.operation.as_str(), "checkout" | "switch")
                .then(|| ned_core::files::sync::replacing_files(cx, &repo.paths().worktree));
            Ok::<_, CmdError>((job, replacements))
        })
        .map_err(CmdError::from)??;
    // Keep the log and stop key live until the child exits, even if its invoking task goes away.
    let repo = repo.clone();
    let task = core.clone();
    let (send, done) = tokio::sync::oneshot::channel();
    core.spawn(ned_core::TaskScope::Detached, "git-process", async move {
        let live = job.submodule_log().cloned();
        let git = async {
            match (op, live.clone()) {
                (GitRun::Write(op) | GitRun::Stoppable(op, _), Some(live)) => {
                    repo.write_watching(op, cancel, move || live.clone().watcher())
                        .await
                }
                (GitRun::Write(op) | GitRun::Stoppable(op, _), None) => {
                    repo.write_cancellable(op, cancel).await
                }
                (GitRun::Mail(inv, files, _), _) => {
                    let input = crate::patch::mailbox(
                        &*task.services().vfs,
                        &files,
                        ned_git::cli::BULK_LIMIT,
                        &cancel,
                    )
                    .await?;
                    let op = WriteOp::raw(inv.input(ned_git::cli::Input::Bytes(input)));
                    repo.write_cancellable(op, cancel).await
                }
                // The live submodule log already echoes progress alongside its stop key.
                (GitRun::Network(op, _), Some(live)) => {
                    repo.network_watching(op, cancel, move || live.clone().watcher())
                        .await
                }
                (GitRun::Network(op, _), None) => {
                    crate::remote::run_with_progress(&task, &repo, op, cancel).await
                }
            }
        };
        let mut result = job.monitor(&task, git).await;
        drop(replacements);
        if let Some(live) = live {
            let (text, diagnostic) = live.finish(None);
            if let Err(GitError::Failed { message, .. }) = &mut result {
                *message = diagnostic.unwrap_or_else(|| first_error(text.as_bytes(), &[], message).into());
            }
            job.live = Some(text);
        }
        let mut rebase = None;
        let recovery = match &result {
            Ok(done) if job.operation == "rebase" => {
                let recovery = recover_autostash(&repo, &done.output.stderr).await;
                if recovery.is_none() && !autostash_conflict(&done.output.stderr) {
                    // Edit, break and --edit-todo exit successfully with the rebase still open.
                    rebase = Some((done.write, closing_line("rebase", Ok(&done.output), false)));
                    job.long = false;
                }
                recovery
            }
            _ => None,
        };
        let closing = task
            .update(|cx| {
                let closing = job.finish(cx, result.as_ref().map(|done| &done.output), recovery);
                // Staging, committing or checking out can change the base of an open comparison.
                if result.is_ok() {
                    comparisons_changed(cx, &repo, classes, &paths);
                }
                closing
            })
            .ok()
            .flatten();
        if worktree && result.is_ok() {
            crate::worktree::refresh_lists(&task, &repo, None).await;
        }
        let _ = send.send(result.map_err(|err| RunError {
            error: job_error(&err, closing, failure),
            cause: Some(Box::new(err)),
        }));
        drop(turn);
        if let Some((write, line)) = rebase {
            job.rebase_completion(&task, &repo, write, line.into()).await;
        }
    });
    done.await.map_err(|_| CmdError::Cancelled)?
}

/// Every view receives the same events. Deduplicate by entry ID so only one follows each job.
pub(crate) fn follow_internal(core: &AsyncCx, ed: &mut Editor, b: BufferId, repo: &RepoHandle) {
    for item in repo.internal_jobs() {
        let log = log_of(ed, repo);
        let mut entries = log.lock();
        if entries.entries.iter().any(|e| e.id == item.id) {
            continue;
        }
        let label: Arc<str> = format!("git {}", item.operation).into();
        entries.entries.push_back(Entry {
            id: item.id,
            args: item.name.clone(),
            exit: Exit::Running {
                heading: format!("git {}", item.name).into(),
                label: Arc::clone(&label),
                blocking: None,
                stop: item.stop,
                queued: item.queued,
                waiting: None,
            },
            output: Arc::from(""),
            closing: None,
        });
        drop(entries);
        LoggedJob {
            id: item.id,
            log,
            repo: Some(repo.clone()),
            buffer: b,
            label,
            operation: item.operation.to_string(),
            activity: item.activity,
            long: false,
            notice: None,
            quiet: true,
            pipes: None,
            live: None,
        }
        .follow_until_closed(core);
    }
}

pub(crate) fn running_label(ed: &Editor, repo: &RepoHandle, buf: BufferId) -> Option<Arc<str>> {
    newest_running(ed, repo, Some(buf)).or_else(|| {
        repo.internal_jobs()
            .into_iter()
            .find(|w| !w.queued)
            .map(|w| format!("git {}", w.operation).into())
    })
}

pub(crate) fn busy_label(ed: &Editor, repo: &RepoHandle) -> Option<Arc<str>> {
    newest_running(ed, repo, None)
}

/// Outside a mode line only commands occupying the repository count.
fn newest_running(ed: &Editor, repo: &RepoHandle, mode_line: Option<BufferId>) -> Option<Arc<str>> {
    let log = ed.ext.get::<Logs>()?.repos.get(&repo.paths().git_dir)?;
    let log = log.lock();
    let mut running = None;
    for entry in log.entries.iter().rev() {
        if let Exit::Running {
            label,
            blocking,
            waiting,
            queued: false,
            ..
        } = &entry.exit
            && (mode_line.is_some()
                || blocking.as_ref().is_some_and(|job| {
                    let state = job.borrow();
                    !(state.editing && state.released_lane)
                }))
        {
            if let (Some(buf), Some(hint)) = (mode_line, waiting) {
                // The mode line drops its whole right side on overflow. Leave half the
                // row for the buffer, position, mode, branch and spinner.
                let cols = crate::split::layout_cols(ed, buf).unwrap_or_default();
                return Some(format!("git {}", hint.for_columns(cols / 2)).into());
            }
            running.get_or_insert_with(|| label.clone());
        }
    }
    running
}

fn controls(ed: &Editor, b: BufferId) -> String {
    let mut keys = KeyNames::new(ed, b);
    let watch = keys.key("git.process_buffer");
    let stop = keys.key_in("git-command-log", "git.process_kill");
    format!("{watch} to watch, {stop} there to stop")
}

/// The command owns one notice across all the reads in its refresh. Another
/// command may already be waiting for those rows with a notice of its own.
pub(crate) fn refresh_from_user(core: &AsyncCx, repo: &RepoHandle, scopes: Scopes) {
    let mut done = repo.refresh_from_user(scopes);
    let delay = core.services().clock.sleep(NOTICE_AFTER);
    let task = core.clone();
    core.spawn(ned_core::TaskScope::Detached, "git-refresh", async move {
        tokio::select! {
            biased;
            _ = &mut done => return,
            () = delay => {}
        }
        let _notice = task.update(|cx| {
            let ed = cx.editor();
            let frame = ed.frames.get(ed.focused_frame()?)?;
            if frame.echo.message.is_some() || !frame.echo.prompts.is_empty() {
                return None;
            }
            let hint = controls(ed, ned_core::keymap::describe::doc_buffer(ed));
            let text: Arc<str> = format!("Running git status ({hint})").into();
            ed.echo_progress(Arc::clone(&text));
            Some(ned_core::redisplay::modeline::WorkNotice::shown(cx, text))
        });
        let _ = done.await;
    });
}

/// Check before prompting or moving point for actions that need Git. Refreshes and actions
/// using only displayed data or the filesystem can proceed during a write.
pub(crate) fn require_idle(ed: &Editor, b: BufferId) -> CmdResult {
    if let Some(git) = sections::ui_buffer(ed, b)
        && git.view().mode() == status::STATUS_MODE
        && let Some(name) = busy_label(ed, git.repo())
    {
        let message = format!("git is busy: {name} ({})", controls(ed, b));
        return Err(CmdError::UserLiteral(message.into()));
    }
    Ok(())
}

pub(crate) fn comparisons_changed(
    cx: &mut Cx<'_>,
    repo: &RepoHandle,
    classes: Classes,
    paths: &Affected<PathBuf>,
) {
    crate::side_by_side::refresh_pairs(cx, |owner, file, base| {
        owner.same(repo) && base_changed(base, classes, paths, &repo.paths().worktree, file)
    });
    ned_core::compare::bases_changed(cx, |ed, b, base| {
        let Some(file) = ed.buffers.get(b).and_then(|buffer| buffer.file.as_ref()) else {
            return false;
        };
        let file = file.canonical.as_deref().unwrap_or(&file.path);
        base_changed(base, classes, paths, &repo.paths().worktree, file)
            && sections::repo_of(ed, b).is_none_or(|r| r.same(repo))
    });
}

/// A directory pathspec also covers every file beneath it.
fn base_changed(
    base: &ned_core::compare::base::Base,
    classes: Classes,
    paths: &Affected<PathBuf>,
    worktree: &std::path::Path,
    file: &std::path::Path,
) -> bool {
    use ned_core::compare::base::Base;
    if !file.starts_with(worktree) {
        return false;
    }
    match base {
        Base::Index | Base::Stage(_) => {
            classes.contains(Classes::INDEX)
                && match paths {
                    Affected::All => true,
                    Affected::Keys(keys) => file.ancestors().any(|path| keys.contains(path)),
                }
        }
        Base::Revision(rev) => {
            classes.contains(Classes::REFS)
                && !(matches!(rev.len(), 40 | 64) && rev.bytes().all(|byte| byte.is_ascii_hexdigit()))
        }
        Base::Buffer(_) => false,
    }
}

/// Keep quick jobs quiet. Also used to throttle live output.
const NOTICE_AFTER: Duration = Duration::from_millis(200);

/// Preserve the original reason when an editor was cancelled or a stale selection prevented a run.
pub(super) fn job_error(
    err: &GitError,
    closing: Option<Arc<str>>,
    fallback: impl FnOnce(&GitError) -> CmdError,
) -> CmdError {
    match (err, closing) {
        (GitError::EditCancelled { .. } | GitError::Changed(_), _) | (_, None) => fallback(err),
        (GitError::Cancelled | GitError::Stopped { .. }, Some(line)) => CmdError::Stopped(line),
        (_, Some(line)) => CmdError::UserLiteral(line),
    }
}

/// Network operations can run arbitrary git commands.
fn is_long(name: &str, inv: &GitInvocation) -> bool {
    matches!(
        name,
        "clone"
            | "fetch"
            | "pull"
            | "push"
            | "rebase"
            | "submodule update"
            | "submodule add"
            | "submodule sync"
            | "submodule init"
            | "submodule deinit"
    ) || inv.classes().contains(Classes::NETWORK)
}

fn operation(name: String, inv: &GitInvocation) -> String {
    if name == "push"
        && inv
            .args()
            .iter()
            .take_while(|a| *a != "--")
            .any(|a| a == "--dry-run")
    {
        return "push --dry-run".into();
    }
    name
}

/// After this much inactivity Git may be waiting for input. Time in the editor doesn't count.
const SILENCE: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
struct WaitingHint {
    detail: Arc<str>,
    compact: Arc<str>,
}

impl WaitingHint {
    fn for_columns(&self, room: usize) -> Arc<str> {
        if crate::log::cells(&self.detail) <= room {
            self.detail.clone()
        } else {
            self.compact.clone()
        }
    }
}

fn waiting_hint(text: &str, operation: &str, manager: bool, stop: &str) -> WaitingHint {
    let last = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or(operation);
    let who = if manager {
        "Git Credential Manager sign-in — "
    } else {
        ""
    };
    let brief = if manager {
        "Credential Manager sign-in".to_owned()
    } else {
        format!("{operation} · input?")
    };
    WaitingHint {
        detail: format!(
            "may be waiting for input: {who}{} ({stop} stops it)",
            head(last, 160)
        )
        .into(),
        compact: format!("{brief} ({stop} stops it)").into(),
    }
}

/// Check executable names only. Helper arguments and credentials must stay out of the display.
async fn credential_manager(core: &AsyncCx, handle: &ned_proc::JobHandle) -> bool {
    let Ok(pid) = handle.started().await else {
        return false;
    };
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::detached(), move |_| {
            let inspector = ned_platform::proc::inspector();
            let Ok(group) = ned_platform::proc::Group::led_by(pid) else {
                return false;
            };
            group.members().into_iter().any(|id| {
                inspector
                    .exe(id)
                    .and_then(|exe| exe.file_stem().map(|n| n.to_string_lossy().to_ascii_lowercase()))
                    .is_some_and(|name| name.starts_with("git-credential-manager"))
            })
        })
        .await
        .unwrap_or(false)
}

/// Decode on the pipe reader. A single pending wake covers any number of batches while
/// the view draws. UTF-8, escapes and redraws continue only on their own pipe.
#[derive(Debug, Default)]
struct LiveOutput {
    pipes: Mutex<LivePipes>,
}

#[derive(Debug)]
struct LivePipes {
    stdout: ShownText,
    stderr: ShownText,
    /// The first diagnostic can scroll out of the output kept for display.
    diagnostic: Option<Arc<str>>,
}

impl Default for LivePipes {
    fn default() -> Self {
        Self {
            stdout: ShownText::tail(OUTPUT_MAX),
            stderr: ShownText::tail(OUTPUT_MAX),
            diagnostic: None,
        }
    }
}

impl OutputLog for LiveOutput {
    fn watcher(self: Arc<Self>) -> ned_git::cli::Watcher {
        *self.pipes.lock() = LivePipes::default();
        Box::new(move |stream, bytes| {
            let mut pipes = self.pipes.lock();
            let LivePipes {
                stdout,
                stderr,
                diagnostic,
            } = &mut *pipes;
            let pipe = match stream {
                OutputStream::Stderr => stderr,
                OutputStream::Stdout | OutputStream::Pty => stdout,
            };
            pipe.push_with_lines(bytes, |line| {
                let line = line.trim_ascii();
                if ned_git::cli::failure_reason(line.as_bytes())
                    || diagnostic.is_none() && is_diagnostic(line.as_bytes())
                {
                    *diagnostic = Some(head(line, DIAGNOSTIC_MAX).into());
                }
            });
        })
    }
}

impl LiveOutput {
    fn text(&self) -> Arc<str> {
        let pipes = self.pipes.lock();
        live_text(pipes.stdout.as_str(), pipes.stderr.as_str())
    }

    fn finish(&self, cancelled: Option<&str>) -> (Arc<str>, Option<Arc<str>>) {
        let pipes = std::mem::take(&mut *self.pipes.lock());
        let (stderr, cut) = pipes.stderr.finish();
        let (mut stderr, _) = ned_git::ops::editor_lines(stderr.into());
        if let Some(note) = cancelled {
            stderr = editor_failure_replaced(&stderr, note).into();
        }
        let text = finished_text(
            pipes.stdout.finish(),
            (String::from_utf8_lossy(&stderr).into_owned(), cut),
        );
        (text, pipes.diagnostic)
    }
}

fn tail(text: &str, room: usize) -> &str {
    let mut start = text.len().saturating_sub(room);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn live_text(stdout: &str, stderr: &str) -> Arc<str> {
    let separate = !stdout.is_empty() && !stdout.ends_with('\n') && !stderr.is_empty();
    let room = OUTPUT_MAX - usize::from(separate);
    let err = tail(stderr, (room / 2).max(room.saturating_sub(stdout.len())));
    let out = tail(stdout, room - err.len());
    let separator = if separate { "\n" } else { "" };
    format!("{out}{separator}{err}").into()
}

/// Where to find a clone started from a buffer outside a repository.
struct CloneBuffer(BufferId);

pub(super) struct LoggedJob {
    id: u64,
    log: Arc<Mutex<Log>>,
    repo: Option<RepoHandle>,
    buffer: BufferId,
    label: Arc<str>,
    operation: String,
    activity: watch::Receiver<Activity>,
    long: bool,
    /// Only update or clear the echo while it still holds this job's notice.
    notice: Option<Arc<str>>,
    /// Internal work and commands with their own notice leave the echo alone.
    quiet: bool,
    pipes: Option<Arc<LiveOutput>>,
    live: Option<Arc<str>>,
}

fn rebase_finished(snapshot: &RepoSnapshot, write: u64) -> bool {
    snapshot.writes == write && snapshot.rows_ready(Scopes::SEQUENCE) && snapshot.sequence.is_none()
}

impl LoggedJob {
    /// The caller already has the exit and Git's output. Only the closing line needs
    /// the sequencer state from the repository's normal post-write refresh.
    async fn rebase_completion(&self, core: &AsyncCx, repo: &RepoHandle, write: u64, line: Arc<str>) {
        let mut events = repo.subscribe();
        let mut snapshot = repo.snapshot();
        while snapshot.writes < write {
            if events.recv().await.is_err() {
                return;
            }
            snapshot = repo.snapshot();
        }
        if !rebase_finished(&snapshot, write) {
            return;
        }
        let _ = core.update(|cx| {
            let mut log = self.log.lock();
            let Some(entry) = log.entries.iter_mut().find(|e| e.id == self.id) else {
                return;
            };
            entry.closing = Some(Arc::clone(&line));
            drop(log);
            self.render(cx);
            let ed = cx.editor();
            if !sections::is_shown(ed, self.buffer)
                && let Some(frame) = ed.focused_frame().and_then(|id| ed.frames.get(id))
                && frame.echo.message.is_none()
                && frame.echo.prompts.is_empty()
            {
                ed.message_literal(line);
            }
        });
    }

    /// Submodule jobs use their log as the progress display as well.
    fn submodule_log(&self) -> Option<&Arc<LiveOutput>> {
        self.pipes
            .as_ref()
            .filter(|_| self.operation.starts_with("submodule "))
    }

    /// A listing or internal job has no final capture. Its producer owns the activity sender.
    fn follow_until_closed(mut self, core: &AsyncCx) {
        let task = core.clone();
        core.spawn(ned_core::TaskScope::Detached, "git-monitor", async move {
            self.follow(&task).await;
            let _ = task.update(|cx| {
                self.log.lock().entries.retain(|e| e.id != self.id);
                self.clear_notice(cx.editor());
                if let Some(repo) = &self.repo {
                    sections::update_mode_lines(cx.editor(), repo);
                }
                self.render(cx);
            });
        });
    }

    pub(super) fn listing(
        core: &AsyncCx,
        repo: &RepoHandle,
        inv: &GitInvocation,
        stop: CancelToken,
    ) -> CmdResult {
        core.update(|cx| Self::start(cx, Some(repo), inv, stop, false))??
            .follow_until_closed(core);
        Ok(())
    }

    pub(super) fn clone_from(
        cx: &mut Cx<'_>,
        origin: BufferId,
        inv: &GitInvocation,
        stop: CancelToken,
    ) -> Result<Self, CmdError> {
        let repo = sections::repo_of(cx.editor(), origin);
        // The clone writes elsewhere: the repository it starts from stays free.
        let mut job = Self::start(cx, repo.as_ref(), inv, stop, false)?;
        job.show_notice(cx, "");
        if repo.is_none()
            && let Some(buffer) = cx.editor().buffers.get_mut(origin)
        {
            buffer.ext.insert(CloneBuffer(job.buffer));
        }
        Ok(job)
    }

    fn start(
        cx: &mut Cx<'_>,
        repo: Option<&RepoHandle>,
        inv: &GitInvocation,
        stop: CancelToken,
        blocks: bool,
    ) -> Result<Self, CmdError> {
        let (b, log) = if let Some(repo) = repo {
            let b = buffer(cx, repo)?;
            (b, log_of(cx.editor(), repo))
        } else {
            // A clone may start outside any repository and fail before its destination exists.
            let spec = BufferSpec {
                history: HistoryPolicy::None,
                ..BufferSpec::new("process: clone", BufferKind::Log)
                    .tool(kind::GIT)
                    .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS)
            };
            let ed = cx.editor();
            let mode = ned_core::mode::named(ed, PROCESS_MODE)
                .ok_or_else(|| CmdError::user("The git-command-log mode is not defined"))?;
            let b = ed.create_buffer(spec);
            activate::set_major(cx, b, mode).map_err(|err| CmdError::user(err.to_string()))?;
            let log = Arc::<Mutex<Log>>::default();
            if let Some(buffer) = cx.editor().buffers.get_mut(b) {
                buffer.ext.insert(sections::CLICKS);
                buffer.ext.insert(log.clone());
            }
            (b, log)
        };
        let label: Arc<str> = command_label(inv.args()).into();
        let name = result_name(inv.args());
        let pipes = (!inv.classes().is_read()).then(|| Arc::new(LiveOutput::default()));
        let activity = match &pipes {
            Some(log) if !name.starts_with("submodule ") => inv.observe_log(log.clone()),
            _ => inv.observe(),
        };
        let id = log.lock().push(Entry {
            id: 0,
            args: Arc::from(words(inv.args())),
            exit: Exit::Running {
                heading: Arc::clone(&label),
                label: Arc::clone(&label),
                stop,
                blocking: blocks.then(|| activity.clone()),
                queued: true,
                waiting: None,
            },
            output: Arc::from(""),
            closing: None,
        });
        if let Some(repo) = repo {
            sections::update_mode_lines(cx.editor(), repo);
        } else {
            sections::show_process(cx.editor(), b, Some(&label));
        }
        let job = Self {
            id,
            log,
            repo: repo.cloned(),
            buffer: b,
            label,
            long: is_long(&name, inv),
            pipes,
            operation: operation(name, inv),
            activity,
            notice: None,
            quiet: false,
            live: None,
        };
        job.render(cx);
        Ok(job)
    }

    fn notice_text(&self, ed: &Editor, output: &str) -> Arc<str> {
        let hint = controls(ed, ned_core::keymap::describe::doc_buffer(ed));
        let state = self.activity.borrow();
        if let Some(step) = state.probe {
            return format!("Running {step} for {} ({hint})", self.label).into();
        }
        if state.job.is_none() && !output.is_empty() {
            return format!("{output} for {} ({hint})", self.label).into();
        }
        if state.job.is_none() {
            return format!("Queued {} ({hint})", self.label).into();
        }
        let mut text = format!("Running {} ({hint})", self.label);
        if self.submodule_log().is_some()
            && let Some(line) = output.lines().next_back()
        {
            text.push_str(": ");
            text.push_str(head(line, 256));
        }
        text.into()
    }

    fn show_notice(&mut self, cx: &mut Cx<'_>, output: &str) {
        if self.quiet || self.notice.is_some() {
            return;
        }
        let ed = cx.editor();
        let notice = self.notice_text(ed, output);
        if self.long {
            ed.messages.push(Arc::clone(&notice));
        }
        ed.echo_progress(Arc::clone(&notice));
        self.notice = Some(notice);
    }

    /// Race updates with completion so neither a timer nor an older output batch can
    /// overwrite the closing line. A waiting turn in the queue has no silence deadline.
    pub(super) async fn monitor<T>(&mut self, core: &AsyncCx, job: impl Future<Output = T>) -> T {
        tokio::pin!(job);
        tokio::select! {
            biased;
            done = &mut job => done,
            () = self.follow(core) => job.await,
        }
    }

    async fn follow(&mut self, core: &AsyncCx) {
        let clock = &core.services().clock;
        let mut notice = clock.sleep(NOTICE_AFTER);
        let mut in_editor = false;
        let mut warned = self.quiet || self.notice.is_some();
        let mut next_render = clock.now();
        let mut redraw = false;
        let mut silent = None;
        let mut inspection: std::pin::Pin<Box<dyn Future<Output = bool> + '_>> =
            Box::pin(std::future::pending());
        loop {
            let deadline = silent;
            tokio::select! {
                () = &mut notice, if !warned && !in_editor => {
                    warned = true;
                    if !self.activity.borrow().editing {
                        let _ = core.update(|cx| self.show_notice(cx, &self.live_text()));
                    }
                }
                changed = self.activity.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let editing = {
                        let state = self.activity.borrow_and_update();
                        if state.job.is_none() {
                            continue;
                        }
                        state.editing
                    };
                    if editing != in_editor {
                        in_editor = editing;
                        if editing {
                            let _ = core.update(|cx| self.clear_notice(cx.editor()));
                            self.notice = None;
                        } else {
                            notice = clock.sleep(NOTICE_AFTER);
                            warned = self.quiet;
                        }
                    }
                    inspection = Box::pin(std::future::pending());
                    silent = (!editing).then(|| clock.now() + SILENCE);
                    redraw = true;
                }
                // Coalesce output without delaying the close notification. A finished
                // refresh must lose its spinner before the new rows appear.
                () = clock.sleep_until(next_render), if redraw => {
                    redraw = false;
                    next_render = clock.now() + NOTICE_AFTER;
                    let text = self.live_text();
                    let _ = core.update(|cx| self.publish(cx, text, None));
                }
                () = async { if let Some(at) = deadline { clock.sleep_until(at).await; } }, if !redraw && deadline.is_some() => {
                    silent = None;
                    self.show_waiting(core, false);
                    if let Some(handle) = self.activity.borrow().job.clone() {
                        inspection = Box::pin(async move { credential_manager(core, &handle).await });
                    }
                }
                manager = &mut inspection => {
                    inspection = Box::pin(std::future::pending());
                    if manager {
                        self.show_waiting(core, true);
                    }
                }
            }
        }
    }

    fn show_waiting(&mut self, core: &AsyncCx, manager: bool) {
        if self.activity.has_changed().unwrap_or(true) {
            return;
        }
        let text = self.live_text();
        let _ = core.update(|cx| {
            // The process buffer may have been closed and reopened while Git was silent.
            let ed = cx.editor();
            let mut keys = KeyNames::new(ed, ned_core::keymap::describe::doc_buffer(ed));
            let stop = keys.key_in("git-command-log", "git.process_kill");
            let hint = waiting_hint(&text, &self.operation, manager, &stop);
            self.publish(cx, text, Some(hint));
        });
    }

    fn live_text(&self) -> Arc<str> {
        let state = self.activity.borrow();
        if state.probe.is_none()
            && let Some(live) = self.submodule_log()
        {
            drop(state);
            return live.text();
        }
        let tail = state.tail();
        drop(state);
        kept(&tail, &[])
    }

    fn publish(&mut self, cx: &mut Cx<'_>, text: Arc<str>, hint: Option<WaitingHint>) {
        let mut log = self.log.lock();
        let Some(entry) = log.entries.iter_mut().find(|e| e.id == self.id) else {
            return;
        };
        let Exit::Running { queued, waiting, .. } = &mut entry.exit else {
            return;
        };
        *queued = false;
        *waiting = hint;
        entry.output = text.clone();
        drop(log);
        if let Some(repo) = &self.repo {
            sections::update_mode_lines(cx.editor(), repo);
        }
        if let Some(notice) = &self.notice
            && let Some(id) = cx.editor().focused_frame()
            && cx
                .editor()
                .frames
                .get(id)
                .and_then(|f| f.echo.message.as_ref())
                .is_some_and(|m| Arc::ptr_eq(m, notice))
        {
            let ed = cx.editor();
            let text = self.notice_text(ed, &text);
            let Some(frame) = ed.frames.get_mut(id) else {
                return;
            };
            frame.echo.message = Some(Arc::clone(&text));
            self.notice = Some(text);
        }
        self.render(cx);
    }

    fn render(&self, cx: &mut Cx<'_>) {
        if let Some(repo) = &self.repo {
            if let Some(b) = sections::find_view(cx.editor(), repo, PROCESS_MODE) {
                sections::request_render(cx.editor(), b);
            }
        } else if let Some(faces) = Faces::of(cx.editor()) {
            let mut w = SectionWriter::with_visibility(visibility::snapshot(cx.editor(), self.buffer));
            ProcessView {
                log: self.log.clone(),
                faces,
            }
            .write(&mut w);
            let _ = ned_core::section::render_inline(cx, self.buffer, w.finish());
        }
    }

    fn clear_notice(&self, ed: &mut Editor) {
        if let Some(notice) = &self.notice {
            ed.clear_echo_if(notice);
        }
    }

    /// Publishes the exit, final output and closing line together.
    pub(super) fn finish(
        &self,
        cx: &mut Cx<'_>,
        result: Result<&GitOutput, &GitError>,
        warning: Option<Arc<str>>,
    ) -> Option<Arc<str>> {
        // A synthetic result such as a local stash drop has no child or pipe output.
        let live = self.live.clone().or_else(|| {
            let pipes = self.pipes.as_ref()?;
            self.activity.borrow().job.as_ref()?;
            let note = match result {
                Err(err @ GitError::EditCancelled { .. }) => Some(err.to_string()),
                _ => None,
            };
            Some(pipes.finish(note.as_deref()).0)
        });
        let (exit, output) = outcome(result, live.as_ref());
        // Even a quick job needs a closing line if the user stopped it.
        let stopped = matches!(result, Err(GitError::Stopped { .. } | GitError::Cancelled));
        let closing = warning.or_else(|| {
            (self.long || stopped).then(|| closing_line(&self.operation, result, self.live.is_some()).into())
        });
        let mut log = self.log.lock();
        if let Some(entry) = log.entries.iter_mut().find(|e| e.id == self.id) {
            entry.exit = exit;
            entry.output = output;
            entry.closing.clone_from(&closing);
        }
        drop(log);

        let ed = cx.editor();
        self.clear_notice(ed);
        if let Some(repo) = &self.repo {
            sections::stop_waiting(ed, repo);
            sections::update_mode_lines(ed, repo);
            if sections::repo_ui(ed, repo).set_error(result.err().and_then(header)) {
                sections::request_renders(ed, repo);
            }
        } else {
            sections::show_process(ed, self.buffer, None);
        }
        // A command error propagates to the echo area through the command dispatcher.
        let buffer = match &self.repo {
            Some(repo) => sections::find_view(ed, repo, PROCESS_MODE),
            None => Some(self.buffer),
        };
        if matches!(result, Err(GitError::Stopped { locks: Some(_), .. }))
            && let Some(line) = &closing
        {
            ed.message_literal(Arc::clone(line));
        }
        if let Some(line) = &closing
            && result.is_ok()
            && !buffer.is_some_and(|b| sections::is_shown(ed, b))
        {
            ed.message_literal(Arc::clone(line));
        }
        self.render(cx);
        closing
    }

    /// A clone opens the new repository's status, so its log needs a copy of the clone result.
    pub(super) fn record_in(&self, ed: &mut Editor, repo: &RepoHandle) {
        let entry = self.log.lock().entries.iter().find(|e| e.id == self.id).cloned();
        if let Some(entry) = entry {
            log_of(ed, repo).lock().push(entry);
            if let Some(b) = sections::find_view(ed, repo, PROCESS_MODE) {
                sections::request_render(ed, b);
            }
        }
    }
}

fn is_diagnostic(line: &[u8]) -> bool {
    let bare = line.strip_prefix(b"remote: ").unwrap_or(line);
    [b"fatal:".as_slice(), b"error:", b"git: ", b"ssh: "]
        .iter()
        .any(|prefix| bare.starts_with(prefix))
}

fn first_error(stderr: &[u8], stdout: &[u8], fallback: &str) -> String {
    if ned_git::cli::failure_reason(fallback.as_bytes()) {
        return fallback.to_owned();
    }
    let newline = |b: &u8| matches!(b, b'\r' | b'\n');
    let lines = || {
        stderr
            .split(newline)
            .chain(stdout.split(newline))
            .map(<[u8]>::trim_ascii)
    };
    let diagnostic = lines().find(|line| is_diagnostic(line)).or_else(|| {
        lines().find(|line| {
            !line.starts_with(b"Cloning into ")
                && matches!(
                    parse_segment(&String::from_utf8_lossy(line)),
                    Some(ProgressEvent::Message(_))
                )
        })
    });
    ShownText::of(diagnostic.unwrap_or(fallback.as_bytes()), DIAGNOSTIC_MAX).0
}

fn unstored_autostash(stderr: &[u8]) -> Option<&str> {
    stderr.split(|&b| matches!(b, b'\r' | b'\n')).find_map(|line| {
        let oid = std::str::from_utf8(line.trim_ascii().strip_prefix(b"error: cannot store ")?).ok()?;
        (crate::revision::is_full_oid(oid) && !oid.bytes().all(|b| b == b'0')).then_some(oid)
    })
}

/// Rebase can remove its autostash file and exit zero even if both apply and
/// store failed. Preserve the object without replacing any existing ref.
async fn recover_autostash(repo: &RepoHandle, stderr: &[u8]) -> Option<Arc<str>> {
    let oid = unstored_autostash(stderr)?;
    let backup = format!("refs/wip/autostash/{oid}");
    let args = ["update-ref", "--no-deref", &backup, oid, ""];
    let op = WriteOp::raw(GitInvocation::new(Classes::REFS, args));
    let message = match repo.write(op).await {
        Ok(_) => format!("Git could not store the autostash. Saved it at {backup}."),
        Err(err) => format!("Git could not store autostash {oid}. Could not save a recovery ref: {err}"),
    };
    Some(message.into())
}

fn autostash_conflict(stderr: &[u8]) -> bool {
    // Merely saving the autostash on quit also prints "Your changes are safe in the stash".
    let mut lines = stderr
        .split(|&b| matches!(b, b'\r' | b'\n'))
        .map(<[u8]>::trim_ascii)
        .filter(|line| !line.is_empty());
    while let Some(line) = lines.next() {
        if line == b"Applying autostash resulted in conflicts."
            || (line == b"Your local changes are stashed, however applying them"
                && lines
                    .next()
                    .is_some_and(|next| next.starts_with(b"resulted in conflicts.")))
        {
            return true;
        }
    }
    false
}

fn closing_line(name: &str, result: Result<&GitOutput, &GitError>, live: bool) -> String {
    match result {
        // Git can finish the rebase successfully even when applying its autostash conflicted.
        Ok(done) if autostash_conflict(&done.stderr) => {
            format!("Autostash conflicts after {name}. Your changes are in the stash.")
        }
        Ok(done) => {
            // An interactive edit or break stops successfully, with more of the rebase to do.
            if name == "rebase"
                && let Some(stop) = done
                    .stderr
                    .split(|&b| matches!(b, b'\r' | b'\n'))
                    .map(<[u8]>::trim_ascii)
                    .rfind(|line| line.starts_with(b"Stopped at "))
            {
                return ShownText::of(stop, DIAGNOSTIC_MAX).0;
            }
            format!("{name} finished in {} s", done.exit.duration.as_secs())
        }
        Err(GitError::Stopped {
            locks: Some(advice), ..
        }) => format!("{name} stopped: {advice}"),
        Err(GitError::Cancelled | GitError::Stopped { .. }) => format!("{name} stopped"),
        Err(GitError::EditCancelled { .. }) => format!("{name} canceled by user"),
        Err(GitError::Failed {
            status,
            message,
            stdout,
            stderr,
            ..
        }) => {
            let mut error = if live {
                message.to_string()
            } else {
                first_error(stderr, stdout, message)
            };
            let lower = error.to_ascii_lowercase();
            if lower.contains("filename too long") || lower.contains("file name too long") {
                error.push_str(" (on Windows, check core.longpaths)");
            } else if lower.contains("transport 'file' not allowed") {
                error.push_str(" (check protocol.file.allow for this trusted local source)");
            }
            match code(*status) {
                Some(code) => format!("{name} failed (exit {code}): {error}"),
                None => format!("{name} failed: {error}"),
            }
        }
        Err(err) => format!("{name} failed: {err}"),
    }
}

/// The live log has already decoded both pipes through EOF. Its raw capture can be
/// many megabytes of redraws even when only one line remains.
fn outcome(result: Result<&GitOutput, &GitError>, live: Option<&Arc<str>>) -> (Exit, Arc<str>) {
    let output = |out: &[u8], err: &[u8]| live.cloned().unwrap_or_else(|| kept(out, err));
    match result {
        Ok(done) => (Exit::Done(done.code()), output(&done.stdout, &done.stderr)),
        Err(GitError::Failed {
            status,
            stdout,
            stderr,
            ..
        }) => (Exit::Done(code(*status)), output(stdout, stderr)),
        Err(
            err @ GitError::EditCancelled {
                status,
                stdout,
                stderr,
                ..
            },
        ) => (
            Exit::Done(code(*status)),
            live.cloned()
                .unwrap_or_else(|| kept(stdout, &editor_failure_replaced(stderr, &err.to_string()))),
        ),
        Err(GitError::Stopped { stdout, stderr, .. }) => (Exit::Done(None), output(stdout, stderr)),
        Err(GitError::Cancelled) => (Exit::Done(None), Arc::from("")),
        Err(err) => (Exit::Done(None), kept(err.to_string().as_bytes(), &[])),
    }
}

fn code(status: ned_proc::ExitStatus) -> Option<i32> {
    match status {
        ned_proc::ExitStatus::Code(code) => Some(code),
        ned_proc::ExitStatus::Signal(_) | ned_proc::ExitStatus::NotStarted => None,
    }
}

/// Git reports a cancelled editor as a failure.
fn editor_failure_replaced(stderr: &[u8], note: &str) -> Vec<u8> {
    let failure = |line: &[u8]| {
        let line = line.to_ascii_lowercase();
        line.starts_with(b"error: there was a problem with the editor")
            || line.starts_with(b"please supply the message using either -m or -f option.")
    };
    let mut output = Vec::with_capacity(stderr.len() + note.len() + 1);
    let mut noted = false;
    for line in stderr.split_inclusive(|&b| b == b'\n') {
        if !failure(line) {
            output.extend_from_slice(line);
        } else if !noted {
            output.extend_from_slice(note.as_bytes());
            output.push(b'\n');
            noted = true;
        }
    }
    if !noted {
        if !output.is_empty() && !output.ends_with(b"\n") {
            output.push(b'\n');
        }
        output.extend_from_slice(note.as_bytes());
        output.push(b'\n');
    }
    output
}

fn kept(stdout: &[u8], stderr: &[u8]) -> Arc<str> {
    let decode = |bytes: &[u8]| {
        let mut shown = ShownText::tail(OUTPUT_MAX);
        for chunk in bytes.chunks(OUTPUT_MAX) {
            shown.push(chunk);
        }
        shown.finish()
    };
    finished_text(decode(stdout), decode(stderr))
}

/// Reserve half the space for stderr so diagnostics and hook output survive long listings.
fn finished_text((out_text, out_cut): (String, bool), (err_text, err_cut): (String, bool)) -> Arc<str> {
    let err_room = (OUTPUT_MAX / 2).max(OUTPUT_MAX.saturating_sub(out_text.len()));
    let err = tail(&err_text, err_room);
    let out = tail(&out_text, OUTPUT_MAX - err.len());
    let mut text = String::with_capacity(out.len() + err.len());
    for (part, whole, cut) in [(out, &out_text, out_cut), (err, &err_text, err_cut)] {
        if !part.is_empty() && !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        if cut || part.len() < whole.len() {
            text.push_str("[…]\n");
        }
        text.push_str(part);
    }
    Arc::from(text)
}

fn head(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(crate) fn summary(err: &GitError) -> Arc<str> {
    match err {
        GitError::Failed { message, .. } => {
            let bare = ["error: ", "fatal: ", "git: "]
                .iter()
                .find_map(|prefix| message.strip_prefix(prefix));
            bare.map_or_else(|| Arc::clone(message), Arc::from)
        }
        other => Arc::from(other.to_string()),
    }
}

/// Cancellation, trust refusals and stale selections leave the `GitError!` header clear.
fn header(err: &GitError) -> Option<Arc<str>> {
    match err {
        GitError::Cancelled
        | GitError::Stopped { .. }
        | GitError::EditCancelled { .. }
        | GitError::Untrusted { .. }
        | GitError::IndexMoved
        | GitError::Changed(_)
        | GitError::HeadMoved => None,
        other => Some(summary(other)),
    }
}

fn failure(err: &GitError) -> CmdError {
    match err {
        GitError::Cancelled | GitError::Stopped { .. } => CmdError::Quit,
        GitError::EditCancelled { .. }
        | GitError::Untrusted { .. }
        | GitError::IndexMoved
        | GitError::HeadMoved => CmdError::user(err.to_string()),
        GitError::Changed(why) => CmdError::UserLiteral(Arc::clone(why)),
        other => CmdError::user(format!("Git error: {}  [Type $ for details]", summary(other))),
    }
}

fn process_command(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    if let Some(repo) = sections::repo_of(ed, inv.buffer) {
        return show(cx, &repo).map(drop);
    }
    let b = ed
        .buffers
        .get(inv.buffer)
        .and_then(|b| b.ext.get::<CloneBuffer>())
        .map(|clone| clone.0)
        .filter(|&b| ed.buffers.get(b).is_some())
        .ok_or_else(|| CmdError::user("Not inside a git repository"))?;
    sections::show_other(cx, b, true).map(drop)
}

async fn process_kill(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (standalone, at) = core.update(|cx| {
        let ed = cx.editor();
        let standalone = ed
            .buffers
            .get(inv.buffer)
            .and_then(|b| b.ext.get::<Arc<Mutex<Log>>>().cloned());
        let in_log = standalone.is_some()
            || sections::ui_buffer(ed, inv.buffer).is_some_and(|git| git.view().mode() == PROCESS_MODE);
        let at = if in_log {
            let (b, p) = ned_core::list::grammar::point(cx, &inv).ok_or(CmdError::Cancelled)?;
            Some(entry_at(cx.editor(), b, p).ok_or(CmdError::Cancelled)?)
        } else {
            None
        };
        Ok::<_, CmdError>((standalone, at))
    })??;
    let log = match standalone {
        Some(log) => log,
        None => {
            let repo = menus::current_repository(&core, &inv).await?;
            core.update(|cx| log_of(cx.editor(), &repo))?
        }
    };
    let commands: Vec<_> = log
        .lock()
        .entries
        .iter()
        .filter(|e| matches!(e.exit, Exit::Running { .. }))
        .map(|e| (e.id, Arc::clone(&e.args)))
        .collect();
    let id = match (at, commands.as_slice()) {
        // A finished entry still identifies the command the user meant.
        (Some(id), _) => id,
        (None, [command]) => command.0,
        (None, []) => return Err(CmdError::user("No git command is running")),
        (None, [first, ..]) => {
            // The picker merges rows matching the default. Give even identical redacted
            // commands distinct rows and carry the entry ID through selection.
            let rows: Vec<_> = commands
                .iter()
                .map(|(id, line)| {
                    Candidate::new(format!("{line} [#{id}]")).with_target(Target::Custom(Arc::new(*id)))
                })
                .collect();
            let default = Arc::clone(&rows[0].text);
            match menus::pick_candidate(&core, &inv, "Kill git", rows, Some(&default)).await? {
                Choice::Candidate(Candidate {
                    target: Some(Target::Custom(target)),
                    ..
                }) => target.downcast_ref::<u64>().copied(),
                Choice::Input(text) if text.is_empty() => Some(first.0),
                _ => None,
            }
            .ok_or_else(|| CmdError::user("No command selected"))?
        }
    };
    let (line, cancel) = log
        .lock()
        .entries
        .iter()
        .find_map(|entry| match &entry.exit {
            Exit::Running { stop, .. } if entry.id == id => Some((Arc::clone(&entry.args), stop.clone())),
            _ => None,
        })
        .ok_or_else(|| CmdError::user("That command ended"))?;
    if !menus::confirm(&core, &inv, &format!("Kill git {line}? ")).await? {
        return Err(CmdError::user("Abort"));
    }
    cancel.cancel();
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let git = ned_core::mode::named(reg.editor(), GIT_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the git-page mode is not defined")))?;
    let owner = reg.unit();
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Git Process")),
        ..mode_def(
            PROCESS_MODE,
            git,
            owner,
            "The log of the git commands run for a repository.",
        )
    })?;
    reg.command(CommandDef::anywhere(
        "git.process_buffer",
        "Show this repository's git process log with the newest command open, or the clone started from this buffer.",
        Handler::Sync(process_command),
    ))?;
    reg.command(CommandDef::anywhere(
        "git.process_kill",
        "Stop a running git command of this repository after asking; in the process buffer, the one at point.",
        Handler::Async(|c, i, a| Box::pin(process_kill(c, i, a))),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebase_completion_requires_a_current_sequencer_read_for_this_write() {
        let mut snapshot = RepoSnapshot::default();
        snapshot.writes = 2;
        assert!(!rebase_finished(&snapshot, 2));
        snapshot.answered = Scopes::SEQUENCE;
        assert!(rebase_finished(&snapshot, 2));
        assert!(!rebase_finished(&snapshot, 1));
        snapshot.pending = Scopes::SEQUENCE;
        assert!(!rebase_finished(&snapshot, 2));
        snapshot.pending = Scopes::empty();
        snapshot.failed = Scopes::SEQUENCE;
        assert!(!rebase_finished(&snapshot, 2));
    }

    #[test]
    fn an_unstored_autostash_needs_a_complete_object_name() {
        for len in [40, 64] {
            let oid = "a".repeat(len);
            let text = format!("Rebasing (2/2)\rerror: cannot store {oid}\r\nSuccessfully rebased.\n");
            assert_eq!(unstored_autostash(text.as_bytes()), Some(oid.as_str()));
        }
        assert_eq!(unstored_autostash(b"error: cannot store abcd\n"), None);
        assert_eq!(unstored_autostash(b"error: cannot store refs/stash\n"), None);
    }

    #[test]
    fn rebase_can_exit_zero_at_an_edit_stop_or_after_an_autostash_conflict() {
        let mut out = GitOutput {
            exit: ned_proc::ExitInfo {
                status: ned_proc::ExitStatus::Code(0),
                ..ned_proc::ExitInfo::NOT_STARTED
            },
            stdout: Default::default(),
            stderr: "warning: LF will be replaced by CRLF\n".into(),
            truncated: false,
            edit_cancelled: false,
        };
        assert!(closing_line("rebase", Ok(&out), false).starts_with("rebase finished in "));
        out.stderr =
            "Rebasing (1/2)\rStopped at abc1234...  # Subject\r\nYou can amend the commit now".into();
        assert_eq!(
            closing_line("rebase", Ok(&out), false),
            "Stopped at abc1234...  # Subject"
        );
        let push = GitInvocation::new(Classes::NETWORK, ["push", "--dry-run", "origin"]);
        let name = operation(result_name(push.args()), &push);
        assert_eq!(
            closing_line(&name, Ok(&out), false),
            "push --dry-run finished in 0 s"
        );
        out.stderr =
            "Applying autostash resulted in conflicts.\r\nYour changes are safe in the stash.\r\n".into();
        let line = closing_line("rebase", Ok(&out), false);
        assert!(line.contains("conflicts") && line.contains("in the stash"));
        out.stderr =
            "Your local changes are stashed, however applying them\nresulted in conflicts.  You can either resolve".into();
        assert!(closing_line("rebase", Ok(&out), false).contains("conflicts"));
        out.stderr =
            "Autostash exists; creating a new stash entry.\nYour changes are safe in the stash.\n".into();
        assert!(!autostash_conflict(&out.stderr));
    }

    #[test]
    fn a_rejected_ref_explains_the_failure_in_both_the_header_and_the_log() {
        let reason = "! [rejected] main -> main (stale info)";
        let text = format!("remote: Total 3 (delta 0)\n {reason}\nerror: failed to push some refs\n");
        let message = ned_git::cli::failure_message(&[], text.as_bytes(), ned_proc::ExitStatus::Code(1));
        assert_eq!(message, reason);
        assert_eq!(first_error(text.as_bytes(), &[], &message), reason);
    }

    #[test]
    fn the_header_and_log_keep_the_cause_before_advice_or_a_summary() {
        for (reason, tail) in [
            (
                "The previous cherry-pick is now empty.",
                "Otherwise, please use 'git cherry-pick --skip'",
            ),
            ("warning: execution failed: exit 7", "git rebase --continue"),
            (
                "ned: this message needs ned-edit",
                "error: there was a problem with the editor 'printf ...'",
            ),
            (
                "error: Couldn't load public key missing",
                "error: failed to write commit object\nfatal: revert failed",
            ),
        ] {
            let text = format!("Rebasing (1/2)\r{reason}\n{tail}\n");
            let message = ned_git::cli::failure_message(&[], text.as_bytes(), ned_proc::ExitStatus::Code(1));
            assert_eq!(message, reason);
            assert_eq!(first_error(text.as_bytes(), &[], &message), reason);
        }
    }

    #[test]
    fn process_headings_keep_argument_boundaries_after_redaction() {
        let args = ["add", "--", "a b", "a", "b", "", "x\ny"].map(std::ffi::OsString::from);
        assert_eq!(words(&args), r#"add -- "a b" a b "" "x\ny""#);
        assert_eq!(command_label(&args), format!("git {}", words(&args)));
        assert_eq!(
            words(&["https://me:secret@host/a b".into()]),
            r#""https://host/a b""#
        );
    }

    #[test]
    fn url_user_information_is_removed_before_clipping() {
        let inv = GitInvocation::read([
            "fetch",
            "https://user:password@example.org/x",
            "--repo=ssh://me@host/a@b",
        ]);
        assert_eq!(
            command_label(inv.args()),
            "git fetch https://example.org/x --repo=ssh://host/a@b"
        );
        assert_eq!(
            words(inv.args()),
            "fetch https://example.org/x --repo=ssh://host/a@b"
        );
    }

    #[test]
    fn redraws_and_split_characters_belong_to_their_pipe() {
        let live = Arc::new(LiveOutput::default());
        let mut write = live.clone().watcher();
        write(OutputStream::Stderr, b"Progress 10%\r");
        write(OutputStream::Stdout, b"Checkout of Zo\xc3");
        assert!(live.text().contains("Progress 10%"));
        write(OutputStream::Stderr, b"Progress 50%\r");
        write(OutputStream::Stdout, b"\xab\n");
        write(OutputStream::Stderr, b"Progress 100%\n");
        assert_eq!(&*live.text(), "Checkout of Zoë\nProgress 100%\n");
        write(OutputStream::Stderr, b"\nNED-EDITOR: FINISHED\n");
        assert_eq!(&*live.finish(None).0, "Checkout of Zoë\nProgress 100%\n");
    }

    #[test]
    fn output_is_cut_at_a_character_boundary() {
        let long = "é".repeat(OUTPUT_MAX);
        let kept_out = kept(long.as_bytes(), b"");
        assert!(kept_out.len() <= OUTPUT_MAX + 8);
        assert!(kept_out.starts_with("[…]\n"));
        assert!(!kept_out.contains('\u{fffd}'), "no character is cut in two");
        assert_eq!(&*kept(b"40%\r90%", b"error: offline"), "90%\nerror: offline");
        let both = kept(&vec![b'o'; OUTPUT_MAX - 4], b"errors");
        assert!(
            both.starts_with("[…]\noo") && both.ends_with("oo\nerrors"),
            "standard output is cut where it is, standard error stays whole"
        );
        let mut hook = vec![b'e'; 2 * OUTPUT_MAX];
        hook.extend_from_slice(b"\nerror: hook failed\n");
        let long_err = kept(b"out\n", &hook);
        assert!(
            long_err.starts_with("out\n[…]\neee") && long_err.ends_with("\nerror: hook failed\n"),
            "standard error fills what standard output left"
        );
        assert_eq!(long_err.len(), OUTPUT_MAX + "[…]\n".len());
    }
}

#[cfg(test)]
mod comparison_changes {
    use super::*;
    use std::path::Path;

    #[test]
    fn staging_waits_only_for_overlapping_entries_of_the_same_index() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.run("index turns", |core| async move {
            let cancel = CancelToken::detached();
            let dir = Path::new("one");
            let a = [RepoPath::from("a")];
            let b = [RepoPath::from("b")];
            let first = index_turn(&core, dir, &a, &cancel).await.expect("first");
            let mut same = std::pin::pin!(index_turn(&core, dir, &a, &cancel));
            assert!(futures_util::poll!(same.as_mut()).is_pending());
            index_turn(&core, dir, &b, &cancel).await.expect("another file");
            index_turn(&core, Path::new("two"), &a, &cancel)
                .await
                .expect("another index");
            let mut all = std::pin::pin!(index_turn(&core, dir, &[], &cancel));
            assert!(futures_util::poll!(all.as_mut()).is_pending());
            drop(first);
            let second = same.await.expect("second");
            assert!(futures_util::poll!(all.as_mut()).is_pending());
            drop(second);
            all.await.expect("stage all");
        })
        .expect("turns completed");
    }
}
