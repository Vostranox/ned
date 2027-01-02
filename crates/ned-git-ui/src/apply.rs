// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Stage, unstage, discard and reverse use marks first, then the region or the section at point.
//! Bulk operations ignore the selection. Dispatch and confirmation follow Magit.
//! File and hunk indices refer to the displayed diff, even after a refresh.
//! Each write checks the files and index entries it depends on before every attempt.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ned_base::{BufferId, CancelToken, Generation, ItemKey, Pos, Prio, ViewId};
use ned_core::command::{ArgSpec, ArgValue, Args, StaticPlace, cancellable};
use ned_core::files::attribution::{Claimant, claim};
use ned_core::files::visit::{is_directory, moves::MoveVisits};
use ned_core::prompt::{Asker, ask};
use ned_core::redisplay::modeline::WorkNotice;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::{IdentityTable, SectionState, section_at};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, TaskScope};
use ned_git::gix_reads::{IndexEntries, IndexEntry};
use ned_git::parse::diff::{DiffSet, FileDiff, FileStatus};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::parse::sequencer::SequenceKind;
use ned_git::parse::status_v2::{Change as Status, Code, StatusEntry};
use ned_git::patch::RegionLines;
use ned_git::repo::class::Classes;
use ned_git::{ApplyArgs, GitError, PatchBuilder, PatchError, RepoHandle, RepoSnapshot, Scopes, WriteOp};
use ned_platform::fs::{FileKind, Stat, if_present};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio_util::bytes::Bytes;

use crate::AsyncRun;
use crate::diff_buffer::{self, Query};
use crate::marks;
use crate::process_buffer::{self, GitRun};
use crate::safety::{self, Plan, Stamps, file_changed};
use crate::sections::{
    self, Change, HunkPart, PendingPoint, PendingRow, SectionData, SectionTarget, Successor, What,
};
use crate::{selection, stash};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Verb {
    Stage,
    StageIntent,
    StageAll,
    StageAllUntracked,
    Unstage,
    UnstageAll,
    Discard,
    Reverse,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Scope {
    Untracked(Vec<RepoPath>),
    List(Change),
    Files(Change, Vec<usize>),
    Hunks(Change, usize, Vec<usize>),
    /// A pseudo-hunk of one file (a mode change, a rename).
    Part(Change, usize, HunkPart),
    Region(Change, usize, usize, RegionLines),
}

impl Scope {
    fn is_staged(&self) -> bool {
        matches!(
            self,
            Scope::List(Change::Staged)
                | Scope::Files(Change::Staged, _)
                | Scope::Hunks(Change::Staged, ..)
                | Scope::Part(Change::Staged, ..)
                | Scope::Region(Change::Staged, ..)
        )
    }
}

#[derive(Clone, Debug)]
struct Picked {
    buf: BufferId,
    repo: RepoHandle,
    snapshot: Arc<RepoSnapshot>,
    query: Option<Query>,
    scope: Option<Scope>,
    /// Section identities in position order. A render can replace the items while a prompt is open.
    keys: Vec<SectionTarget>,
    from_region: bool,
    marked: bool,
}

type Selected = (Arc<RepoSnapshot>, Option<Scope>, Vec<ItemKey>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PatchOf {
    Files(Vec<usize>),
    Hunks(usize, Vec<usize>),
    Part(usize, HunkPart),
    Region(usize, usize, RegionLines),
}

impl PatchOf {
    pub(crate) fn files(&self) -> &[usize] {
        match self {
            PatchOf::Files(files) => files,
            PatchOf::Hunks(file, _) | PatchOf::Part(file, _) | PatchOf::Region(file, ..) => {
                std::slice::from_ref(file)
            }
        }
    }

    /// Git needs both paths to recognise a copy, even though only its destination changes.
    async fn read(
        &self,
        picked: &Picked,
        shown: &DiffSet,
        staged: bool,
        cancel: &CancelToken,
    ) -> Result<DiffSet, CmdError> {
        let paths: Vec<_> = self
            .files()
            .iter()
            .filter_map(|&i| shown.files.get(i))
            .flat_map(|f| f.orig.iter().chain([&f.path]).cloned())
            .collect();
        if let Some(query) = &picked.query
            && query.worktree != staged
        {
            // Reproduce the displayed hunk boundaries, but read only the selected paths.
            let args = query
                .args
                .iter()
                .take_while(|arg| *arg != "--")
                .cloned()
                .chain([std::ffi::OsString::from("--")])
                .chain(paths.iter().map(RepoPath::to_os_string));
            let now = picked
                .repo
                .read(ned_git::ops::DiffQuery::new(args), cancel.clone())
                .await
                .map_err(sections::git_error)?;
            if now.truncated {
                return Err(CmdError::user(PatchError::Truncated.to_string()));
            }
            return Ok(now);
        }
        picked
            .repo
            .diff_now(staged, &paths, cancel.clone())
            .await
            .map_err(sections::git_error)
    }

    /// Match the selected changes in the fresh diff. A whole file needs both sides unchanged.
    fn again(&self, shown: &DiffSet, now: &DiffSet) -> Result<PatchOf, CmdError> {
        let file = |index: usize| {
            shown
                .files
                .get(index)
                .ok_or_else(|| CmdError::user(PatchError::NoFile(index).to_string()))
        };
        let hunks = |index: usize, hunks: &[usize]| {
            let shown = file(index)?;
            now.same_hunks(shown, hunks)
                .ok_or_else(|| file_changed(&shown.path))
        };
        Ok(match self {
            PatchOf::Files(files) => {
                let mut matched = Vec::with_capacity(files.len());
                let find = files_by_path(now, files.len());
                for &index in files {
                    let before = file(index)?;
                    let (index, _) = find(&before.path)
                        .filter(|(_, file)| *file == before)
                        .ok_or_else(|| file_changed(&before.path))?;
                    matched.push(index);
                }
                PatchOf::Files(matched)
            }
            PatchOf::Hunks(index, wanted) => {
                let (index, found) = hunks(*index, wanted)?;
                PatchOf::Hunks(index, found)
            }
            PatchOf::Region(index, hunk, lines) => {
                let (index, found) = hunks(*index, &[*hunk])?;
                PatchOf::Region(index, found[0], lines.clone())
            }
            PatchOf::Part(index, part) => {
                let shown = file(*index)?;
                let same = |now: &FileDiff| match part {
                    HunkPart::Modes => now.modes_text() == shown.modes_text(),
                    HunkPart::Rename => now.rename_text() == shown.rename_text(),
                    HunkPart::Hunk(_) => false,
                };
                now.file(&shown.path)
                    .filter(|(_, now)| same(now))
                    .map(|(index, _)| PatchOf::Part(index, *part))
                    .ok_or_else(|| file_changed(&shown.path))?
            }
        })
    }

    pub(crate) fn build(&self, patches: &PatchBuilder<'_>, reverse: bool) -> Result<Bytes, PatchError> {
        match self {
            PatchOf::Files(files) => patches.files(files),
            PatchOf::Hunks(file, hunks) => patches.hunks(*file, hunks, reverse),
            PatchOf::Part(file, HunkPart::Modes) => patches.modes(*file),
            PatchOf::Part(file, HunkPart::Rename) => patches.rename(*file),
            PatchOf::Part(file, HunkPart::Hunk(hunk)) => patches.hunk(*file, *hunk, reverse),
            PatchOf::Region(file, hunk, lines) => lines.patch(patches, *file, *hunk, reverse),
        }
    }

    fn reapply(&self, staged: &DiffSet, work: &DiffSet) -> Result<Bytes, PatchError> {
        use ned_git::parse::diff::parse;

        let patches = PatchBuilder::new(staged);
        let project = |patch: Bytes| PatchBuilder::new(&parse(&patch)).reapply(work);
        // If the whole hunk was reversed, the lines outside the selection are still the old ones.
        if let Self::Region(file, hunk, lines) = self
            && let Ok(whole) = project(patches.hunk(*file, *hunk, true)?)
        {
            return lines.patch(&PatchBuilder::new(&parse(&whole)), 0, 0, false);
        }
        project(self.build(&patches, true)?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    WorkTree,
    Index,
    Both,
}

/// Conditions a whole-file command rechecks before writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    /// Untracked paths, intent to add when requested.
    Untracked(bool),
    /// A rename uses both names on disk and in the index.
    Rename,
    Unstaged,
    Staged,
}

enum Step {
    /// Stage all changes (including untracked files if true), or unstage all (`None`).
    All(Option<bool>),
    Write(Box<WriteOp>, Expect),
    Restore(Vec<RepoPath>),
    Patch(Change, PatchOf, Target),
    /// Remove `paths` from the index and the surviving `files` from the work tree.
    Delete {
        paths: Vec<RepoPath>,
        files: Vec<RepoPath>,
    },
    Untracked(Vec<RepoPath>),
    Remove(Removal),
    MakeDir(PathBuf),
}

impl Step {
    fn write(op: WriteOp, expect: Expect) -> Self {
        Self::Write(Box::new(op), expect)
    }

    fn uses_git(&self) -> bool {
        !matches!(self, Step::Untracked(_) | Step::Remove(_) | Step::MakeDir(_))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Removal {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
    /// Untracked rows that disappear when these leaves are removed.
    untracked: Option<Vec<RepoPath>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PointMove {
    Stay,
    /// The optional list type receives point when the whole list disappears.
    Successor(Option<&'static str>),
}

struct Action {
    steps: Vec<Step>,
    /// The confirmations, asked in order before anything runs.
    questions: Vec<String>,
    point: PointMove,
    claims: Vec<PathBuf>,
    /// Bulk commands dim entire lists.
    dim: Option<&'static [&'static str]>,
    notes: Vec<String>,
}

impl Action {
    fn new(steps: Vec<Step>, point: PointMove) -> Action {
        Action {
            steps,
            questions: Vec::new(),
            point,
            claims: Vec::new(),
            dim: None,
            notes: Vec::new(),
        }
    }

    fn asking(mut self, question: String) -> Action {
        self.questions.push(question);
        self
    }

    fn all(stage: Option<bool>) -> Action {
        let (target, lists): (_, &'static [&'static str]) = match stage {
            Some(true) => ("staged", &["unstaged", "untracked"]),
            Some(false) => ("staged", &["unstaged"]),
            None => ("unstaged", &["staged"]),
        };
        let mut action = Self::new(vec![Step::All(stage)], PointMove::Successor(Some(target)));
        action.dim = Some(lists);
        action
    }

    fn claiming(mut self, claims: Vec<PathBuf>) -> Action {
        self.claims = claims;
        self
    }
}

struct Settle {
    claims: Vec<PathBuf>,
    note: Option<String>,
}

async fn discard_at_point(core: AsyncCx, inv: Invocation, args: Args) -> CmdResult {
    use sections::SectionKind::{Stash, Stashes};

    let stash = core.update(|cx| {
        let (b, p) = sections::point_in(cx, &inv)?;
        let ed = cx.editor();
        let kind = sections::value_at(ed, b, p).map(|v| v.kind);
        // Dispatch invokes Discard directly. On a stash row it must use Drop's
        // selection even with files marked. Only an unmarked heading clears all.
        Ok::<_, CmdError>(kind == Some(Stash) || (kind == Some(Stashes) && !marks::any(ed, b)))
    })??;
    if stash {
        return stash::drop_or_clear(core, inv, args).await;
    }
    act(core, inv, Verb::Discard).await
}

async fn act(core: AsyncCx, inv: Invocation, verb: Verb) -> CmdResult {
    core.read(|r| sections::require_current_rows(r.editor(), inv.buffer))??;
    if verb != Verb::Discard {
        core.read(|r| process_buffer::require_idle(r.editor(), inv.buffer))??;
    } else if let Some(stashes) = core.update(|cx| marked_stashes_only(cx, &inv))? {
        return stash::drop_stashes(&core, &inv, stashes).await;
    }
    let mut groups = core.update(|cx| {
        cx.editor().flush(inv.buffer);
        pick_groups(cx, &inv, verb)
    })??;
    let first = groups.first().ok_or_else(|| CmdError::user("Nothing marked"))?;
    if first.scope.is_some()
        && !matches!(verb, Verb::StageAll | Verb::StageAllUntracked | Verb::UnstageAll)
        && first
            .query
            .as_ref()
            .is_some_and(|query| crate::extras::apply_args(&query.args, false).ignore_whitespace)
    {
        return Err(CmdError::user(
            "Show whitespace changes before applying this diff",
        ));
    }
    // A stream can take the section table out of the buffer while we wait for Git or a prompt.
    let targets: Rc<[PendingRow]> = groups
        .iter()
        .flat_map(|group| group.keys.iter().copied().map(PendingRow::Section))
        .collect();
    let table = core.update(|cx| {
        let ed = cx.editor();
        sections::preparing(ed, first.buf, &targets);
        ed.buffers.get(first.buf).map(SectionState::table_for)
    })?;
    let on_heading = !first.from_region && !first.marked;
    let verb = match (verb, &first.scope) {
        (Verb::Stage, Some(Scope::List(Change::Unstaged))) if on_heading => Verb::StageAll,
        (Verb::Unstage, Some(Scope::List(Change::Staged))) if on_heading => Verb::UnstageAll,
        _ => verb,
    };
    let reads = groups.iter().fold(Scopes::empty(), |scopes, picked| {
        scopes | decision_reads(verb, picked.scope.as_ref())
    });
    let current = if reads.is_empty() {
        first.repo.snapshot()
    } else {
        core.update(|cx| cx.gate().keep_until_prompt(inv.id))?;
        reading(&core, &inv, first.repo.live_rows(reads, &inv.cancel))
            .await?
            .map_err(sections::git_error)?
    };
    if (reads.contains(Scopes::STAGED) && current.staged.truncated)
        || (reads.contains(Scopes::UNSTAGED) && current.unstaged.truncated)
    {
        return Err(CmdError::user(PatchError::Truncated.to_string()));
    }
    let (picked, mut plan) = if first.marked {
        marked_plan(&groups, verb, &current)?
    } else {
        let plan = plan(first, verb, &current)?;
        complete(&first.snapshot, first.scope.as_ref(), &plan.steps)?;
        (groups.remove(0), plan)
    };
    let point = table.and_then(|table| point_successor(&table, inv.view, &picked, &plan));
    let rows = match plan.dim {
        Some(types) => types.iter().map(|&ty| PendingRow::List(Arc::from(ty))).collect(),
        None if picked.keys.len() == targets.len() => targets,
        // A marked command may have refused some of the groups.
        None => picked.keys.iter().copied().map(PendingRow::Section).collect(),
    };
    let uses_git = plan.steps.iter().any(Step::uses_git);
    if verb == Verb::Discard && uses_git {
        core.read(|r| process_buffer::require_idle(r.editor(), picked.buf))??;
    }
    expand(&core, &inv, &picked.repo, &mut plan).await?;
    let note = (!plan.notes.is_empty()).then(|| plan.notes.join(". "));
    if plan.steps.is_empty() {
        let why = note.unwrap_or_else(|| "Nothing to do here".to_owned());
        return Err(CmdError::user(why));
    }
    let asking = match verb {
        Verb::Discard => Some("Discard"),
        Verb::Reverse => Some("Reverse"),
        _ => None,
    };
    core.update(|cx| cx.gate().keep_until_prompt(inv.id))?;
    let refresh = |_: &CmdError| {
        picked
            .repo
            .refresh(Scopes::STATUS | Scopes::UNSTAGED | Scopes::STAGED);
    };
    // Capture file versions before asking so confirmation can't cover later edits.
    let selection = bind(&core, &picked, &current, &mut plan, &inv.cancel);
    let steps = reading(&core, &inv, selection).await?.inspect_err(refresh)?;
    inv.cancel.check()?;
    if steps.is_empty() {
        return Ok(());
    }
    if let Some(asking) = asking.filter(|_| picked.marked && picked.keys.len() > 1) {
        plan.questions = vec![format!("{asking} {} marked sections? ", picked.keys.len())];
    }
    for question in &plan.questions {
        confirm(&core, &inv, question).await?;
    }
    // Keys typed meanwhile are for the section point moves to.
    core.update(|cx| cx.gate().keep_until_prompt(inv.id))?;
    let ready = preflight(&core, &picked, steps, &inv.cancel);
    let steps = reading(&core, &inv, ready).await?.inspect_err(refresh)?;
    inv.cancel.check()?;
    let local = core.update(|cx| {
        if uses_git {
            process_buffer::require_idle(cx.editor(), picked.buf)?;
        }
        Ok::<_, CmdError>(begin(cx, &inv, &picked, &plan, rows, point))
    })??;
    let settle = Settle {
        claims: plan.claims,
        note,
    };
    core.update(|cx| {
        cx.spawn(TaskScope::Detached, "git-apply", move |core| {
            Box::pin(finish(core, inv, picked, steps, local, settle))
        });
    })?;
    Ok(())
}

async fn reading<T>(core: &AsyncCx, inv: &Invocation, read: impl Future<Output = T>) -> Result<T, CmdError> {
    let mut read = std::pin::pin!(read);
    tokio::select! {
        biased;
        () = inv.cancel.cancelled() => return Err(sections::git_error(GitError::Cancelled)),
        read = &mut read => return Ok(read),
        () = core.services().clock.sleep(Duration::from_millis(100)) => {}
    }
    let _notice =
        core.update(|cx| WorkNotice::say(cx, "Reading Git changes… \\[keyboard.quit_dwim] to cancel"))?;
    tokio::select! {
        biased;
        read = &mut read => Ok(read),
        () = inv.cancel.cancelled() => Err(sections::git_error(GitError::Cancelled)),
    }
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

fn marked_stashes_only(cx: &mut Cx<'_>, inv: &Invocation) -> Option<stash::Stashes> {
    let (buf, _) = sections::point_in(cx, inv).ok()?;
    if pick_marked(cx, inv).ok()?.is_some() {
        return None;
    }
    stash::Stashes::marked(cx.editor(), buf)
}

fn pick_groups(cx: &mut Cx<'_>, inv: &Invocation, verb: Verb) -> Result<Vec<Picked>, CmdError> {
    // Edits live in unsaved buffers, but Git would act on the original hunks.
    if let Ok((buf, _)) = sections::point_in(cx, inv)
        && crate::diff_edit::has_edits(cx.editor(), buf)
    {
        return Err(CmdError::user(
            "The edits are not saved: leave editing first (\\<git-diff-edit>\\[diff.edit_toggle] saves them and reads the \
             diff again)",
        ));
    }
    let takes = match verb {
        Verb::Stage | Verb::StageIntent => Some("staging takes marked files and hunks"),
        Verb::Unstage => Some("unstaging takes marked files and hunks"),
        Verb::Discard => Some("discarding takes marked files, hunks and stashes"),
        Verb::Reverse => Some("reversing takes marked files and hunks"),
        Verb::StageAll | Verb::StageAllUntracked | Verb::UnstageAll => None,
    };
    if let Some(takes) = takes {
        if let Some(groups) = pick_marked(cx, inv)? {
            return Ok(groups);
        }
        let (buf, _) = sections::point_in(cx, inv)?;
        if let Some(marked) = marks::summary(cx.editor(), buf) {
            return Err(CmdError::user(format!("{marked}: {takes}")));
        }
    }
    Ok(vec![pick(cx, inv, takes.is_some())?])
}

/// Group marks that a single region could select together.
fn pick_marked(cx: &mut Cx<'_>, inv: &Invocation) -> Result<Option<Vec<Picked>>, CmdError> {
    let (buf, _) = sections::point_in(cx, inv)?;
    let ed = cx.editor();
    let marked = marks::marked(ed, buf);
    let (Some(git_buffer), Some(buffer)) = (sections::ui_buffer(ed, buf), ed.buffers.get(buf)) else {
        return Ok(None);
    };
    let mut groups: Vec<Picked> = Vec::new();
    'marks: for key in marked {
        let Some(data) = buffer
            .items
            .get(key)
            .and_then(|item| SectionData::of(ed, buf, item))
        else {
            continue;
        };
        let Some(mut scope) = scope_of(&data.what) else {
            continue;
        };
        let Some(key) = marks::mark_of(ed, buf, key) else {
            continue;
        };
        for group in &mut groups {
            if let Some(into) = &mut group.scope {
                match join(into, scope) {
                    Ok(()) => {
                        group.keys.push(key);
                        continue 'marks;
                    }
                    Err(back) => scope = back,
                }
            }
        }
        groups.push(Picked {
            buf,
            repo: git_buffer.repo().clone(),
            snapshot: data.snapshot,
            query: diff_buffer::live_query(ed, buf),
            scope: Some(scope),
            keys: vec![key],
            from_region: false,
            marked: true,
        });
    }
    Ok((!groups.is_empty()).then_some(groups))
}

fn join(into: &mut Scope, scope: Scope) -> Result<(), Scope> {
    match (into, scope) {
        (Scope::Untracked(paths), Scope::Untracked(more)) => paths.extend(more),
        (Scope::Files(change, files), Scope::Files(other, more)) if *change == other => files.extend(more),
        (Scope::Hunks(change, file, hunks), Scope::Hunks(other, of, more))
            if *change == other && *file == of =>
        {
            hunks.extend(more);
        }
        (_, scope) => return Err(scope),
    }
    Ok(())
}

fn marked_plan(groups: &[Picked], verb: Verb, current: &RepoSnapshot) -> Result<(Picked, Action), CmdError> {
    let mut all = Action::new(Vec::new(), PointMove::Stay);
    let mut keys = Vec::new();
    let mut refusal = None;
    // Discard unstaged changes first because they build on staged changes.
    let staged = |group: &&Picked| group.scope.as_ref().is_some_and(Scope::is_staged);
    let (below, above): (Vec<_>, Vec<_>) = groups.iter().partition(staged);
    for group in above.into_iter().chain(below) {
        match plan(group, verb, current) {
            Ok(one) => {
                complete(&group.snapshot, group.scope.as_ref(), &one.steps)?;
                all.steps.extend(one.steps);
                all.questions.extend(one.questions);
                all.claims.extend(one.claims);
                all.notes.extend(one.notes);
                keys.extend_from_slice(&group.keys);
            }
            Err(err) => {
                refusal.get_or_insert(err);
            }
        }
    }
    let first = groups.first().ok_or_else(|| CmdError::user("Nothing marked"))?;
    if keys.is_empty() {
        return Err(refusal.unwrap_or_else(|| CmdError::user("Nothing marked")));
    }
    let picked = Picked {
        scope: None,
        keys,
        ..first.clone()
    };
    Ok((picked, all))
}

fn pick(cx: &mut Cx<'_>, inv: &Invocation, use_region: bool) -> Result<Picked, CmdError> {
    let (buf, head) = sections::point_in(cx, inv)?;
    let ed = cx.editor();
    let git_buffer = sections::ui_buffer(ed, buf).ok_or_else(|| CmdError::user("Not a git buffer"))?;
    let repo = git_buffer.repo().clone();
    let region = ed
        .views
        .get(inv.view)
        .filter(|v| use_region && v.sels.region.is_active())
        .and_then(|v| v.sels.region(v.sels.primary_index()))
        .filter(|r| !r.is_empty());
    let selected = region.clone().and_then(|r| by_region(ed, buf, inv.view, r));
    if selected.is_none()
        && let Some(r) = &region
        && let Some(buffer) = ed.buffers.get(buf)
        && (selection::in_hunk_body(buffer, r.start) || selection::in_hunk_body(buffer, r.end - 1))
    {
        return Err(CmdError::user(
            "Select lines within one hunk or select hunk headings",
        ));
    }
    // At the region's end, point may already be in the next section.
    let at = region
        .as_ref()
        .map_or(head, |r| head.min(r.end.saturating_sub(1)).max(r.start));
    let (snapshot, scope, keys) = match selected {
        Some(found) => found,
        None => match sections::data_at(ed, buf, at) {
            Some((key, data)) => {
                let scope = scope_of(&data.what);
                (data.snapshot, scope, vec![key])
            }
            None => {
                let state = ed.buffers.get(buf).and_then(|b| b.ext.get::<SectionState>());
                let shown = state.and_then(SectionState::data).and_then(SectionData::snapshot);
                (shown.unwrap_or_else(|| repo.snapshot()), None, Vec::new())
            }
        },
    };
    let keys = keys
        .into_iter()
        .filter_map(|key| marks::mark_of(ed, buf, key))
        .collect();
    Ok(Picked {
        buf,
        repo,
        snapshot,
        query: diff_buffer::live_query(ed, buf),
        scope,
        keys,
        from_region: region.is_some(),
        marked: false,
    })
}

pub(crate) fn has_target(ed: &Editor, b: BufferId, p: Pos, view: ViewId) -> bool {
    use sections::SectionKind::{Stash, Stashes};

    marks::any(ed, b)
        || ed.views.get(view).is_some_and(|v| v.sels.region.is_active())
        || sections::data_at(ed, b, p).is_some_and(|(_, data)| scope_of(&data.what).is_some())
        || sections::value_at(ed, b, p).is_some_and(|v| matches!(v.kind, Stash | Stashes))
}

fn scope_of(what: &What) -> Option<Scope> {
    Some(match what {
        What::List(change) => Scope::List(*change),
        What::Untracked(path) => Scope::Untracked(vec![path.clone()]),
        &What::File { change, file } => Scope::Files(change, vec![file]),
        &What::Hunk {
            change,
            file,
            part: HunkPart::Hunk(hunk),
        } => Scope::Hunks(change, file, vec![hunk]),
        &What::Hunk { change, file, part } => Scope::Part(change, file, part),
        What::Stash(_) | What::Commit(_) | What::Error => return None,
    })
}

fn by_region(ed: &Editor, buf: BufferId, view: ViewId, region: Range<Pos>) -> Option<Selected> {
    let buffer = ed.buffers.get(buf)?;
    let last = region.end.saturating_sub(1).max(region.start);
    let (first_key, first) = sections::data_at(ed, buf, region.start)?;
    let (inner, _) = section_at(ed, buf, last)?;
    let parent = buffer.items.get(first_key)?.parent;
    // Count a nested endpoint as part of the sibling that contains it.
    let mut last_key = inner;
    while last_key != first_key {
        let item = buffer.items.get(last_key)?;
        if item.parent == parent {
            break;
        }
        last_key = item.parent?;
    }
    let state = buffer.ext.get::<SectionState>()?;
    let heading = state.table().get(state.node_of(first_key)?)?.heading.len();
    let start = buffer.items.range(first_key)?.start;
    let in_heading = region.start < start + heading;
    if last_key == first_key {
        if let What::Hunk {
            change,
            file,
            part: HunkPart::Hunk(hunk),
        } = first.what
            && !in_heading
        {
            let text = buffer.text();
            let heading_line = text.line_of(start);
            let (from, to) = (text.line_of(region.start), text.line_of(last));
            let lines = from.saturating_sub(heading_line + 1)..to.saturating_sub(heading_line);
            // Side by side, the region selects the rows it covers on its side.
            let lines = crate::split::region_lines(ed, buf, view, first_key, &region, lines);
            return Some((
                first.snapshot,
                Some(Scope::Region(change, file, hunk, lines)),
                vec![first_key],
            ));
        }
        let scope = scope_of(&first.what);
        return Some((first.snapshot, scope, vec![first_key]));
    }
    let keys = selection::siblings(buffer, region)?;
    let whats: Vec<&What> = keys
        .iter()
        .filter_map(|&key| buffer.items.get(key).and_then(What::of))
        .collect();
    let scope = siblings_scope(&whats)?;
    Some((first.snapshot, Some(scope), keys))
}

fn siblings_scope(whats: &[&What]) -> Option<Scope> {
    match whats.first()? {
        What::Untracked(_) => Some(Scope::Untracked(
            whats
                .iter()
                .filter_map(|w| match w {
                    What::Untracked(path) => Some(path.clone()),
                    _ => None,
                })
                .collect(),
        )),
        &&What::File { change, .. } => Some(Scope::Files(
            change,
            whats
                .iter()
                .filter_map(|w| match w {
                    What::File { file, .. } => Some(*file),
                    _ => None,
                })
                .collect(),
        )),
        &&What::Hunk { change, file, .. } => Some(Scope::Hunks(
            change,
            file,
            whats
                .iter()
                .filter_map(|w| match w {
                    What::Hunk {
                        part: HunkPart::Hunk(h),
                        ..
                    } => Some(*h),
                    _ => None,
                })
                .collect(),
        )),
        _ => None,
    }
}

fn decision_reads(verb: Verb, scope: Option<&Scope>) -> Scopes {
    use Change::{Staged, Unstaged};
    use Scope::{Files, Hunks, List};
    match (verb, scope) {
        (Verb::Stage | Verb::StageIntent, Some(List(Unstaged))) => Scopes::STAGED,
        (Verb::Unstage, Some(List(Staged))) => {
            Scopes::HEAD | Scopes::STAGED | Scopes::UNSTAGED | Scopes::STATUS
        }
        (Verb::Unstage, Some(Files(Staged, _))) => Scopes::HEAD,
        (Verb::Unstage, Some(Files(Unstaged, _)))
        | (Verb::Discard, Some(List(Staged) | Files(Staged, _) | Hunks(Staged, ..))) => {
            Scopes::HEAD | Scopes::STATUS
        }
        (Verb::Discard, Some(List(Unstaged) | Files(Unstaged, _))) => Scopes::STATUS,
        _ => Scopes::empty(),
    }
}

fn plan(picked: &Picked, verb: Verb, current: &RepoSnapshot) -> Result<Action, CmdError> {
    match verb {
        Verb::Stage => stage(picked, false),
        Verb::StageIntent => stage(picked, true),
        Verb::StageAll => Ok(Action::all(Some(false))),
        Verb::StageAllUntracked => Ok(Action::all(Some(true))),
        Verb::Unstage => unstage(picked, current),
        Verb::UnstageAll => Ok(Action::all(None)),
        Verb::Discard => discard(picked, current),
        Verb::Reverse => reverse(picked),
    }
}

fn scope<'a>(picked: &'a Picked, missing: &str) -> Result<&'a Scope, CmdError> {
    picked.scope.as_ref().ok_or_else(|| CmdError::user(missing))
}

/// A list needs the whole diff. Individual selections are checked against a path-limited read.
fn complete(snapshot: &RepoSnapshot, scope: Option<&Scope>, steps: &[Step]) -> CmdResult {
    if let Some(Scope::Files(change, files)) = scope
        && steps.iter().any(|step| match step {
            Step::Write(op, _) => op.invocation().classes().contains(Classes::WORKTREE),
            Step::Delete { .. } | Step::Patch(..) => true,
            _ => false,
        })
        && let Some(diff) = sections::diff_of(snapshot, *change)
        && files.iter().any(|&i| diff.files[i].is_deferred())
    {
        return Err(CmdError::user(PatchError::Truncated.to_string()));
    }
    if !matches!(scope, Some(Scope::List(_))) {
        return Ok(());
    }
    for step in steps {
        let cut = match step {
            Step::Patch(change, ..) => {
                sections::diff_of(snapshot, *change).is_some_and(|diff| diff.truncated)
            }
            Step::Write(_, Expect::Unstaged) => snapshot.unstaged.truncated,
            Step::Write(_, Expect::Staged | Expect::Rename) | Step::Delete { .. } | Step::Restore(_) => {
                snapshot.staged.truncated
            }
            _ => false,
        };
        if cut {
            return Err(CmdError::user(PatchError::Truncated.to_string()));
        }
    }
    Ok(())
}

fn stage(picked: &Picked, intent_to_add: bool) -> Result<Action, CmdError> {
    let snapshot = &picked.snapshot;
    let leaves = PointMove::Successor(Some("staged"));
    Ok(match scope(picked, "Nothing to stage here")? {
        Scope::Untracked(paths) => Action::new(vec![stage_untracked(paths, intent_to_add)], leaves),
        Scope::List(Change::Untracked) => {
            let paths: Vec<RepoPath> = snapshot.status.untracked().cloned().collect();
            Action::new(vec![stage_untracked(&paths, intent_to_add)], leaves)
        }
        Scope::List(Change::Unstaged) => {
            if snapshot.staged.truncated || snapshot.unstaged.truncated {
                return Err(CmdError::user(PatchError::Truncated.to_string()));
            }
            Action::all(Some(false))
        }
        Scope::Files(Change::Unstaged, files) => {
            let paths = paths_of(&snapshot.unstaged, files);
            Action::new(
                vec![Step::write(WriteOp::stage(&paths), Expect::Unstaged)],
                leaves,
            )
        }
        Scope::Hunks(Change::Unstaged, file, hunks) => Action::new(
            vec![Step::Patch(
                Change::Unstaged,
                PatchOf::Hunks(*file, hunks.clone()),
                Target::Index,
            )],
            leaves,
        ),
        Scope::Part(Change::Unstaged, file, part) => Action::new(
            vec![Step::Patch(
                Change::Unstaged,
                PatchOf::Part(*file, *part),
                Target::Index,
            )],
            leaves,
        ),
        Scope::Region(Change::Unstaged, file, hunk, lines) => Action::new(
            vec![Step::Patch(
                Change::Unstaged,
                PatchOf::Region(*file, *hunk, lines.clone()),
                Target::Index,
            )],
            PointMove::Stay,
        ),
        _ => return Err(CmdError::user("Already staged")),
    })
}

fn stage_untracked(paths: &[RepoPath], intent_to_add: bool) -> Step {
    Step::write(
        WriteOp::stage_untracked(paths, intent_to_add),
        Expect::Untracked(intent_to_add),
    )
}

fn unstage(picked: &Picked, current: &RepoSnapshot) -> Result<Action, CmdError> {
    let snapshot = &picked.snapshot;
    let leaves = PointMove::Successor(Some("unstaged"));
    Ok(match scope(picked, "Nothing to unstage here")? {
        Scope::List(Change::Staged) => {
            if snapshot.staged.truncated || snapshot.unstaged.truncated {
                return Err(CmdError::user(PatchError::Truncated.to_string()));
            }
            Action::all(None)
        }
        Scope::Files(Change::Staged, files) => {
            let paths = names_of(&snapshot.staged, files);
            Action::new(
                vec![Step::write(
                    WriteOp::unstage(&paths, current.head.unborn),
                    Expect::Staged,
                )],
                leaves,
            )
        }
        // An intent-to-add file appears unstaged but already has an index entry.
        Scope::Files(Change::Unstaged, files) => {
            let status = statuses(current);
            let intents: Vec<RepoPath> = paths_of(&snapshot.unstaged, files)
                .into_iter()
                .filter(|p| status.get(p).is_some_and(|e| intent_to_add(e)))
                .collect();
            if intents.is_empty() {
                return Err(CmdError::user("Already unstaged"));
            }
            Action::new(
                vec![Step::write(
                    WriteOp::unstage(&intents, current.head.unborn),
                    Expect::Unstaged,
                )],
                PointMove::Successor(None),
            )
        }
        Scope::Hunks(Change::Staged, file, hunks) => Action::new(
            vec![Step::Patch(
                Change::Staged,
                PatchOf::Hunks(*file, hunks.clone()),
                Target::Index,
            )],
            leaves,
        ),
        Scope::Part(Change::Staged, file, part) => Action::new(
            vec![Step::Patch(
                Change::Staged,
                PatchOf::Part(*file, *part),
                Target::Index,
            )],
            leaves,
        ),
        Scope::Region(Change::Staged, file, hunk, lines) => Action::new(
            vec![Step::Patch(
                Change::Staged,
                PatchOf::Region(*file, *hunk, lines.clone()),
                Target::Index,
            )],
            PointMove::Stay,
        ),
        _ => return Err(CmdError::user("Already unstaged")),
    })
}

fn discard(picked: &Picked, current: &RepoSnapshot) -> Result<Action, CmdError> {
    let snapshot = &picked.snapshot;
    match scope(picked, "Nothing to discard here")? {
        Scope::Untracked(paths) => Ok(delete_untracked(paths)),
        Scope::List(Change::Untracked) => {
            let paths: Vec<RepoPath> = snapshot.status.untracked().cloned().collect();
            Ok(delete_untracked(&paths))
        }
        Scope::List(change) => {
            let count = sections::diff_of(snapshot, *change).map_or(0, |d| d.files.len());
            let files: Vec<usize> = (0..count).collect();
            discard_files(picked, current, *change, &files)
        }
        Scope::Files(change, files) => discard_files(picked, current, *change, files),
        // A staged new file has one hunk: discarding it discards the file.
        Scope::Hunks(Change::Staged, file, _)
            if snapshot
                .staged
                .files
                .get(*file)
                .is_some_and(|f| f.status == FileStatus::New) =>
        {
            discard_files(picked, current, Change::Staged, &[*file])
        }
        Scope::Hunks(change, file, hunks) => {
            let question = hunks_question("Discard", snapshot, *change, *file, hunks.len());
            let patch = PatchOf::Hunks(*file, hunks.clone());
            Ok(discard_patch(picked, *change, *file, patch, question))
        }
        Scope::Part(change, file, part) => {
            let patch = PatchOf::Part(*file, *part);
            Ok(discard_patch(
                picked,
                *change,
                *file,
                patch,
                "Discard hunk? ".to_owned(),
            ))
        }
        Scope::Region(change, file, hunk, lines) => {
            let patch = PatchOf::Region(*file, *hunk, lines.clone());
            let plan = discard_patch(picked, *change, *file, patch, "Discard region? ".to_owned());
            Ok(Action {
                point: PointMove::Stay,
                ..plan
            })
        }
    }
}

fn delete_untracked(paths: &[RepoPath]) -> Action {
    Action::new(vec![Step::Untracked(paths.to_vec())], PointMove::Successor(None))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    Patch,
    /// A staged modification of a file the work tree deleted: the index only, the deletion stays.
    IndexOnly,
    Checkout,
    Resurrect,
    Delete,
    /// A staged new file with unstaged edits becomes untracked, keeping them.
    Untrack,
    Rename,
    Restore,
    Keep(&'static str),
    Conflict,
    /// A staged new submodule: refused, as its work tree holds a repository of its own.
    Submodule,
    Binary,
}

fn fate(change: Change, entry: &StatusEntry, binary: bool) -> Fate {
    let Status::Tracked {
        index,
        worktree,
        submodule,
        ..
    } = &entry.change
    else {
        return match entry.change {
            Status::Unmerged { .. } => Fate::Conflict,
            _ => Fate::Keep("not tracked"),
        };
    };
    match change {
        Change::Unstaged | Change::Untracked => match worktree {
            Code::Modified => Fate::Checkout,
            Code::Deleted => Fate::Resurrect,
            Code::Added => Fate::Keep("intent to add"),
            Code::Unmerged => Fate::Conflict,
            Code::Unmodified => Fate::Keep("unchanged now"),
            Code::TypeChanged | Code::Renamed | Code::Copied => Fate::Keep("type change"),
        },
        Change::Staged => match (index, worktree) {
            (Code::Modified, Code::Unmodified) if binary => Fate::Restore,
            (Code::Modified, _) if binary => Fate::Binary,
            (Code::Modified, Code::Deleted) => Fate::IndexOnly,
            (Code::Modified, Code::Unmodified | Code::Modified) => Fate::Patch,
            (Code::Added | Code::Copied, _) if submodule.is_some() => Fate::Submodule,
            (Code::Added | Code::Copied, Code::Modified) => Fate::Untrack,
            (Code::Added | Code::Copied, Code::Unmodified | Code::Deleted) => Fate::Delete,
            (Code::Deleted, _) => Fate::Resurrect,
            (Code::Renamed, _) => Fate::Rename,
            (Code::Unmerged, _) | (_, Code::Unmerged) => Fate::Conflict,
            (Code::Unmodified, _) => Fate::Keep("unchanged now"),
            _ => Fate::Keep("type change"),
        },
    }
}

fn intent_to_add(entry: &StatusEntry) -> bool {
    matches!(
        entry.change,
        Status::Tracked {
            index: Code::Unmodified,
            worktree: Code::Added,
            ..
        }
    )
}

/// After `git rm --cached` the same path can be deleted and untracked. Prefer the tracked entry.
fn statuses(snapshot: &RepoSnapshot) -> FxHashMap<&RepoPath, &StatusEntry> {
    let mut by_path = FxHashMap::default();
    for entry in &snapshot.status.entries {
        if matches!(entry.change, Status::Untracked | Status::Ignored) {
            by_path.entry(&entry.path).or_insert(entry);
        } else {
            by_path.insert(&entry.path, entry);
        }
    }
    by_path
}

#[derive(Default)]
struct Fates {
    /// Indices into the staged diff the user saw.
    patch: Vec<usize>,
    index_only: Vec<usize>,
    checkout: Vec<RepoPath>,
    resurrect: Vec<RepoPath>,
    delete: Vec<RepoPath>,
    /// Subset of `delete` still on disk.
    delete_files: Vec<RepoPath>,
    untrack: Vec<RepoPath>,
    /// The new name, the original one, and whether the work tree still has the file under the new name.
    rename: Vec<(RepoPath, RepoPath, bool)>,
    restore: Vec<RepoPath>,
    kept: Vec<(RepoPath, &'static str)>,
}

fn discard_files(
    picked: &Picked,
    current: &RepoSnapshot,
    change: Change,
    files: &[usize],
) -> Result<Action, CmdError> {
    let snapshot = &picked.snapshot;
    let worktree = &picked.repo.paths().worktree;
    let Some(diff) = sections::diff_of(snapshot, change) else {
        return Ok(Action::new(Vec::new(), PointMove::Stay));
    };
    let mut status = statuses(current);
    let mut fates = Fates::default();
    for &index in files {
        let Some(file) = diff.files.get(index) else {
            continue;
        };
        let path = file.path.clone();
        let Some(entry) = status.get(&path) else {
            continue;
        };
        let (worktree_code, orig) = match &entry.change {
            Status::Tracked { worktree, rename, .. } => (*worktree, rename.as_ref().map(|r| r.from.clone())),
            _ => (Code::Unmodified, None),
        };
        match fate(change, entry, file.binary) {
            Fate::Patch => fates.patch.push(index),
            Fate::IndexOnly => fates.index_only.push(index),
            Fate::Checkout => fates.checkout.push(path),
            Fate::Resurrect => fates.resurrect.push(path),
            Fate::Delete => {
                if worktree_code != Code::Deleted {
                    fates.delete_files.push(path.clone());
                }
                fates.delete.push(path);
            }
            Fate::Untrack => fates.untrack.push(path),
            Fate::Rename => {
                let orig = orig.unwrap_or_else(|| path.clone());
                fates.rename.push((path, orig, worktree_code != Code::Deleted));
            }
            Fate::Restore => fates.restore.push(path),
            Fate::Keep(why) => {
                // Git can show a type change as a deletion and an addition for the same path.
                status.remove(&path);
                fates.kept.push((path, why));
            }
            Fate::Conflict if matches!(picked.scope, Some(Scope::List(_))) && file.is_unmerged_marker() => {
                fates.kept.push((path, "conflict"));
            }
            Fate::Conflict => {
                return Err(CmdError::user(format!(
                    "{path} has conflicts: resolve them first"
                )));
            }
            Fate::Submodule => {
                return Err(CmdError::user(format!(
                    "{path} is a submodule: unstage it instead, its files stay"
                )));
            }
            Fate::Binary => {
                return Err(CmdError::user(
                    "Cannot discard staged changes to binary files, which also have unstaged changes. Unstage instead.",
                ));
            }
        }
    }
    Ok(fates_plan(fates, change, &snapshot.staged, worktree))
}

fn fates_plan(fates: Fates, change: Change, staged: &DiffSet, worktree: &Path) -> Action {
    let mut plan = Action::new(Vec::new(), PointMove::Successor(None));
    let mut claims: Vec<PathBuf> = Vec::new();
    let mut restore = Vec::new();
    if !fates.resurrect.is_empty() {
        plan.questions.push(files_question("Resurrect", &fates.resurrect));
        if change == Change::Staged {
            restore = fates.resurrect;
        } else {
            claims.extend(fates.resurrect.iter().map(|p| p.under(worktree)));
            plan.steps
                .push(Step::write(WriteOp::discard(&fates.resurrect), Expect::Unstaged));
        }
    }
    if !fates.delete.is_empty() {
        plan.steps.push(Step::Delete {
            paths: fates.delete,
            files: fates.delete_files,
        });
    }
    if !fates.rename.is_empty() {
        plan.questions.push(match fates.rename.as_slice() {
            [(path, orig, _)] => format!("Undo rename {} -> {}? ", orig.heading(), path.heading()),
            many => format!("Undo {} renames? ", many.len()),
        });
        for (path, orig, exists) in &fates.rename {
            claims.extend([path.under(worktree), orig.under(worktree)]);
            plan.steps.extend(undo_rename(path, orig, *exists, worktree));
        }
    }
    let discarded: Vec<RepoPath> = fates
        .patch
        .iter()
        .chain(&fates.index_only)
        .filter_map(|&f| staged.files.get(f).map(|f| &f.path))
        .chain(&fates.checkout)
        .chain(&fates.untrack)
        .chain(&fates.restore)
        .cloned()
        .collect();
    if !discarded.is_empty() {
        let kind = if change == Change::Staged {
            "staged"
        } else {
            "unstaged"
        };
        plan.questions
            .push(files_question(&format!("Discard {kind} changes in"), &discarded));
    }
    if !fates.checkout.is_empty() {
        claims.extend(fates.checkout.iter().map(|p| p.under(worktree)));
        plan.steps
            .push(Step::write(WriteOp::discard(&fates.checkout), Expect::Unstaged));
    }
    if !fates.untrack.is_empty() {
        plan.steps
            .push(Step::write(out_of_index(&fates.untrack), Expect::Staged));
    }
    if !fates.patch.is_empty() {
        claims.extend(paths_of(staged, &fates.patch).iter().map(|p| p.under(worktree)));
        plan.steps.push(Step::Patch(
            Change::Staged,
            PatchOf::Files(fates.patch),
            Target::Both,
        ));
    }
    if !fates.index_only.is_empty() {
        plan.steps.push(Step::Patch(
            Change::Staged,
            PatchOf::Files(fates.index_only),
            Target::Index,
        ));
    }
    restore.extend(fates.restore);
    if !restore.is_empty() {
        plan.steps.push(Step::Restore(restore));
    }
    plan.notes.extend(left_alone(&fates.kept));
    plan.claims = claims;
    plan
}

fn out_of_index(paths: &[RepoPath]) -> WriteOp {
    WriteOp::on_paths(Classes::INDEX, &["rm", "--cached", "--force", "--quiet"], paths)
}

fn undo_rename(path: &RepoPath, orig: &RepoPath, exists: bool, worktree: &Path) -> Vec<Step> {
    // Undo the rename in the index alone to preserve the unstaged deletion.
    if !exists {
        return vec![Step::write(
            WriteOp::unstage(&[path.clone(), orig.clone()], false),
            Expect::Staged,
        )];
    }
    let mut steps = Vec::new();
    if let Some(dir) = orig.under(worktree).parent().filter(|d| *d != worktree) {
        steps.push(Step::MakeDir(dir.to_path_buf()));
    }
    steps.push(Step::write(
        crate::commit::file_op(
            Classes::INDEX | Classes::WORKTREE,
            &["mv", "--"],
            vec![path.clone(), orig.clone()],
        ),
        Expect::Rename,
    ));
    steps
}

fn left_alone(kept: &[(RepoPath, &'static str)]) -> Option<String> {
    match kept {
        [] => None,
        [(path, why)] => Some(format!("Left {path} alone ({why})")),
        many => {
            let mut reasons = Vec::new();
            for &(_, why) in many {
                if !reasons.contains(&why) {
                    reasons.push(why);
                }
            }
            Some(format!(
                "Left {} files alone ({})",
                many.len(),
                reasons.join(", ")
            ))
        }
    }
}

fn discard_patch(picked: &Picked, change: Change, file: usize, patch: PatchOf, question: String) -> Action {
    let Some(path) = sections::diff_of(&picked.snapshot, change)
        .and_then(|d| d.files.get(file))
        .map(|f| f.path.clone())
    else {
        return Action::new(Vec::new(), PointMove::Stay);
    };
    let place = match change {
        Change::Staged => Target::Both,
        Change::Unstaged | Change::Untracked => Target::WorkTree,
    };
    Action::new(
        vec![Step::Patch(change, patch, place)],
        PointMove::Successor(None),
    )
    .asking(question)
    .claiming(vec![path.under(&picked.repo.paths().worktree)])
}

pub(crate) async fn staged_patch(
    core: &AsyncCx,
    inv: &Invocation,
    three_way: bool,
) -> Result<(RepoHandle, Bytes, Plan), CmdError> {
    use Change::Staged;

    core.read(|r| process_buffer::require_idle(r.editor(), inv.buffer))??;
    let picked = core.update(|cx| pick(cx, inv, true))??;
    let diff = Arc::clone(&picked.snapshot.staged);
    let of = match picked.scope {
        Some(Scope::Files(Staged, files)) => PatchOf::Files(files),
        Some(Scope::Hunks(Staged, file, hunks)) => PatchOf::Hunks(file, hunks),
        Some(Scope::Part(Staged, file, part)) => PatchOf::Part(file, part),
        Some(Scope::Region(Staged, file, hunk, lines)) => PatchOf::Region(file, hunk, lines),
        _ => return Err(CmdError::user("Nothing to apply here")),
    };
    let repo = &picked.repo;
    let paths = names_of(&diff, of.files());
    let plan = Plan::new("check it and try again");
    reading(core, inv, async {
        let entries = safety::index_entries(repo, &paths).await?;
        check_sources(&diff, true, &paths, &entries)?;
        let plan = plan.working_files(core, repo, &paths).await?;
        // A three-way merge applies the patch to the original blob. A plain Apply starts on disk.
        let patch = if three_way {
            of.build(&PatchBuilder::new(&diff), false)
        } else {
            let work = repo
                .diff_now(false, &paths, inv.cancel.clone())
                .await
                .map_err(sections::git_error)?;
            check_sources(&work, false, &paths, &entries)?;
            core.services()
                .cpu
                .run(Prio::Interactive, inv.cancel.clone(), move |_| {
                    of.reapply(&diff, &work)
                })
                .await?
        };
        let patch = patch.map_err(|e| CmdError::user(e.to_string()))?;
        Ok::<_, CmdError>((repo.clone(), patch, plan.index(&paths, entries)))
    })
    .await?
}

fn reverse(picked: &Picked) -> Result<Action, CmdError> {
    let snapshot = &picked.snapshot;
    let worktree = &picked.repo.paths().worktree;
    let (patch, files, question) = match scope(picked, "Nothing to reverse here")? {
        Scope::List(Change::Staged) => {
            let files: Vec<usize> = (0..snapshot.staged.files.len()).collect();
            let question = files_question("Reverse", &paths_of(&snapshot.staged, &files));
            (PatchOf::Files(files.clone()), files, question)
        }
        Scope::Files(Change::Staged, files) => {
            let question = files_question("Reverse", &paths_of(&snapshot.staged, files));
            (PatchOf::Files(files.clone()), files.clone(), question)
        }
        Scope::Hunks(Change::Staged, file, hunks) => {
            let question = hunks_question("Reverse", snapshot, Change::Staged, *file, hunks.len());
            (PatchOf::Hunks(*file, hunks.clone()), vec![*file], question)
        }
        Scope::Part(Change::Staged, file, part) => (
            PatchOf::Part(*file, *part),
            vec![*file],
            "Reverse hunk? ".to_owned(),
        ),
        Scope::Region(Change::Staged, file, hunk, lines) => (
            PatchOf::Region(*file, *hunk, lines.clone()),
            vec![*file],
            "Reverse region? ".to_owned(),
        ),
        Scope::Untracked(_) | Scope::List(Change::Untracked) => {
            return Err(CmdError::user("Cannot reverse untracked changes"));
        }
        _ => return Err(CmdError::user("Cannot reverse unstaged changes")),
    };
    let claims = paths_of(&snapshot.staged, &files)
        .iter()
        .map(|p| p.under(worktree))
        .collect();
    // Reverse keeps the change staged even as it undoes it on disk.
    let step = Step::Patch(Change::Staged, patch, Target::WorkTree);
    Ok(Action::new(vec![step], PointMove::Stay)
        .asking(question)
        .claiming(claims))
}

fn files_question(prompt: &str, paths: &[RepoPath]) -> String {
    match paths {
        [one] => format!("{prompt} {}? ", one.in_quotes()),
        many => format!("{prompt} {} files? ", many.len()),
    }
}

fn hunks_question(verb: &str, snapshot: &RepoSnapshot, change: Change, file: usize, count: usize) -> String {
    if count == 1 {
        return format!("{verb} hunk? ");
    }
    let name = sections::diff_of(snapshot, change)
        .and_then(|d| d.files.get(file))
        .map(|f| f.path.heading())
        .unwrap_or_default();
    format!("{verb} {count} hunks from {name}? ")
}

fn paths_of(diff: &DiffSet, files: &[usize]) -> Vec<RepoPath> {
    files
        .iter()
        .filter_map(|&f| diff.files.get(f))
        .map(|f| f.path.clone())
        .collect()
}

/// Renames need both index names.
fn names_of(diff: &DiffSet, files: &[usize]) -> Vec<RepoPath> {
    files
        .iter()
        .filter_map(|&f| diff.files.get(f))
        .flat_map(|f| {
            let before = f.orig.iter().filter(|_| f.status == FileStatus::Renamed);
            before.chain([&f.path]).cloned()
        })
        .collect()
}

/// Expands collapsed directory rows to their untracked leaves before asking what to delete.
/// Ignored paths and nested repositories stay on disk.
async fn expand(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle, plan: &mut Action) -> CmdResult {
    let worktree = repo.paths().worktree.clone();
    for step in &mut plan.steps {
        let Step::Untracked(entries) = step else {
            continue;
        };
        let (dirs, mut files): (Vec<_>, Vec<_>) = entries.iter().cloned().partition(RepoPath::is_dir);
        let mut nested = Vec::new();
        if !dirs.is_empty() {
            core.update(|cx| {
                cx.gate().keep_until_prompt(inv.id);
                cx.editor()
                    .message("Checking untracked files for deletion… \\[keyboard.quit_dwim] to cancel");
            })?;
            for path in repo
                .untracked_in(&dirs, inv.cancel.clone())
                .await
                .map_err(sections::git_error)?
            {
                if path.is_dir() {
                    nested.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        if !dirs.is_empty() && ned_git::remote::is_remote(&worktree) {
            files = still_files(core, &inv.cancel, &worktree, files).await?;
        }
        match nested.as_slice() {
            [] => {}
            [one] => plan.notes.push(format!("Left the repository {one} alone")),
            many => plan.notes.push(format!("Left {} repositories alone", many.len())),
        }
        if files.is_empty() {
            *step = Step::Remove(Removal::default());
            continue;
        }
        plan.questions.push(files_question("Delete", &files));
        let files: Vec<PathBuf> = files.iter().map(|p| p.under(&worktree)).collect();
        plan.claims.extend(files.iter().cloned());
        let untracked = entries
            .drain(..)
            .filter(|p| !p.is_dir() || !nested.iter().any(|n| n.as_bytes().starts_with(p.as_bytes())))
            .collect();
        *step = Step::Remove(Removal {
            untracked: Some(untracked),
            files,
            dirs: dirs.iter().map(|d| d.under(&worktree)).collect(),
        });
    }
    plan.steps
        .retain(|step| !matches!(step, Step::Remove(removal) if removal.files.is_empty()));
    Ok(())
}

/// The host listing may be stale by the time we ask for confirmation.
async fn still_files(
    core: &AsyncCx,
    cancel: &CancelToken,
    worktree: &Path,
    files: Vec<RepoPath>,
) -> Result<Vec<RepoPath>, CmdError> {
    let read = safety::file_stats(&*core.services().vfs, worktree, files.iter());
    let live = cancellable(cancel, read).await??;
    cancel.check()?;
    Ok(files
        .into_iter()
        .zip(live)
        .filter_map(|(path, entry)| entry.filter(|stat| stat.kind != FileKind::Dir).map(|_| path))
        .collect())
}

/// Whole files are bound before the question. Patches are made after it, when a hunk may have moved.
enum Ready {
    /// A rename also needs the original file's identity to follow its visit.
    Write(Box<(WriteOp, Plan, Option<Stat>)>),
    Remove(Removal, Stamps),
    MakeDir(PathBuf),
    Patch(Change, PatchOf, Target),
}

impl Ready {
    fn write(op: WriteOp, plan: Plan) -> Ready {
        Ready::Write(Box::new((op, plan, None)))
    }
}

/// Mode zero means Git removed the entry.
pub(crate) fn tracked_entries(entry: &StatusEntry) -> Option<Vec<IndexEntry>> {
    let Status::Tracked { modes, oids, .. } = &entry.change else {
        return None;
    };
    Some(if modes[1] == 0 {
        Vec::new()
    } else {
        vec![IndexEntry {
            stage: 0,
            mode: modes[1],
            oid: oids[1].clone(),
        }]
    })
}

/// Porcelain provides full IDs even for copies, renames and mode changes with no diff ID.
/// A rename leaves no entry under the old name.
pub(crate) fn shown_index(shown: &RepoSnapshot, paths: &[RepoPath]) -> Option<IndexEntries> {
    let status = statuses(shown);
    let mut renamed = None;
    let mut entries = IndexEntries::new();
    for path in paths {
        if let Some(tracked) = status.get(path).and_then(|entry| tracked_entries(entry)) {
            if !tracked.is_empty() {
                entries.insert(path.clone(), tracked);
            }
        } else {
            let sources = renamed.get_or_insert_with(|| {
                shown
                    .staged
                    .files
                    .iter()
                    .filter(|f| f.status == FileStatus::Renamed)
                    .filter_map(|f| f.orig.as_ref())
                    .collect::<FxHashSet<_>>()
            });
            if !sources.contains(path) {
                return None;
            }
        }
    }
    Some(entries)
}

/// Keep the first match, like DiffSet::file, when a type change has two rows.
fn files_by_path<'a>(diff: &'a DiffSet, count: usize) -> impl Fn(&RepoPath) -> Option<(usize, &'a FileDiff)> {
    let mut files = FxHashMap::default();
    if count > 1 {
        for (index, file) in diff.files.iter().enumerate() {
            files.entry(&file.path).or_insert((index, file));
        }
    }
    move |path| {
        if count > 1 {
            files.get(path).copied()
        } else {
            diff.file(path)
        }
    }
}

fn check_sources(diff: &DiffSet, staged: bool, paths: &[RepoPath], entries: &IndexEntries) -> CmdResult {
    let find = files_by_path(diff, paths.len());
    for path in paths {
        if let Some((_, file)) = find(path) {
            check_source(file, staged, entries)?;
        }
    }
    Ok(())
}

/// The patch may abbreviate or omit IDs. The write checks full IDs and modes again.
fn check_source(file: &FileDiff, staged: bool, entries: &IndexEntries) -> CmdResult {
    // A combined diff names several parents. The plan keeps all of their stages.
    if file.combined {
        return Ok(());
    }
    let Some((old, new)) = file.blobs() else {
        return Ok(());
    };
    let id = if staged { new } else { old };
    let entry = entries.get(&file.path).map(Vec::as_slice).unwrap_or_default();
    let matches = match entry {
        [] => id.bytes().all(|b| b == b'0'),
        [one] if one.stage == 0 => one.oid.starts_with(id),
        _ => false,
    };
    if !matches {
        return Err(file_changed(&file.path));
    }
    Ok(())
}

/// Status may already describe a replacement while the old diff is still on screen.
/// Without a blob ID, match the complete file header against Git before trusting status.
async fn staged_entries(
    picked: &Picked,
    paths: &[RepoPath],
    cancel: &CancelToken,
) -> Result<IndexEntries, CmdError> {
    let shown = &picked.snapshot;
    let entries = shown_index(shown, paths).ok_or_else(|| file_changed(&paths[0]))?;
    let find = files_by_path(&shown.staged, paths.len());
    let mut verify = Vec::new();
    for path in paths {
        if let Some((index, file)) = find(path) {
            check_source(file, true, &entries)?;
            if file.blobs().is_none() || shown.staged.truncated || picked.query.is_some() {
                verify.push(index);
            }
        }
    }
    if !verify.is_empty() {
        let selected = PatchOf::Files(verify);
        let now = selected.read(picked, &shown.staged, true, cancel).await?;
        check_files(&selected, &shown.staged, &now, true, &entries)?;
    }
    Ok(entries)
}

/// A deferred heading has only the name and status. Its index entries still have to
/// match the displayed porcelain, and no hunk can be built from the placeholder.
fn check_files(
    selected: &PatchOf,
    shown: &DiffSet,
    now: &DiffSet,
    staged: bool,
    entries: &IndexEntries,
) -> CmdResult {
    let find = files_by_path(now, selected.files().len());
    for &i in selected.files() {
        let before = &shown.files[i];
        let (_, file) = find(&before.path).ok_or_else(|| file_changed(&before.path))?;
        if before != file
            && !(before.is_deferred() && before.status == file.status && before.orig == file.orig)
        {
            return Err(file_changed(&before.path));
        }
        check_source(file, staged, entries)?;
    }
    Ok(())
}

/// Unchanged work-tree text is unsafe to restore if the index changed underneath it.
async fn check_unstaged(
    picked: &Picked,
    paths: &[RepoPath],
    entries: &IndexEntries,
    cancel: &CancelToken,
) -> CmdResult {
    let shown = &picked.snapshot;
    let status = statuses(shown);
    let before = files_by_path(&shown.unstaged, paths.len());
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let (index, file) = before(path).ok_or_else(|| file_changed(path))?;
        files.push(index);
        // A path marker alone cannot distinguish two conflicts at the same name.
        let matches = match status.get(path).copied() {
            Some(StatusEntry {
                change: Status::Unmerged { stages, .. },
                ..
            }) => entries.get(path) == Some(stages),
            _ if file.status == FileStatus::Unmerged => false,
            None => file.blobs().is_some(),
            Some(entry) => {
                intent_to_add(entry)
                    || tracked_entries(entry).is_none_or(|expected| {
                        entries.get(path).map(Vec::as_slice).unwrap_or_default() == expected.as_slice()
                    })
            }
        };
        if !matches {
            return Err(file_changed(path));
        }
    }
    let selected = PatchOf::Files(files);
    let now = selected.read(picked, &shown.unstaged, false, cancel).await?;
    check_files(&selected, &shown.unstaged, &now, false, entries)
}

async fn bind_write(
    core: &AsyncCx,
    picked: &Picked,
    mut op: WriteOp,
    expect: Expect,
    questions: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<Ready, CmdError> {
    let (repo, shown) = (&picked.repo, &picked.snapshot);
    let mut plan = Plan::new("check it and try again");
    if let Expect::Untracked(intent) = expect {
        let (dirs, mut files): (Vec<_>, Vec<_>) = op.touched().iter().cloned().partition(RepoPath::is_dir);
        // Expand directories once so a retry can't stage files added during the wait.
        if !dirs.is_empty() {
            files.extend(
                repo.untracked_in(&dirs, cancel.clone())
                    .await
                    .map_err(sections::git_error)?,
            );
            if files.is_empty() {
                return Err(file_changed(&dirs[0]));
            }
            op = WriteOp::stage_untracked(&files, intent);
        }
    }
    let paths = op.touched();
    if paths.is_empty() {
        return Err(CmdError::user("Nothing to do here"));
    }
    // Forced cached removal can discard the last copy if the file changes during a lock wait.
    let removing = op.invocation().args().first().is_some_and(|arg| arg == "rm");
    if op.invocation().classes().contains(Classes::WORKTREE)
        && op.invocation().args().first().is_some_and(|arg| arg == "restore")
    {
        plan = plan.restore_files(core, repo, paths).await?;
    } else if !matches!(expect, Expect::Staged | Expect::Rename) || removing {
        plan = plan.working_files(core, repo, paths).await?;
    }
    let entries = match expect {
        Expect::Untracked(_) => IndexEntries::new(),
        Expect::Unstaged => {
            let entries = safety::index_entries(repo, paths).await?;
            check_unstaged(picked, paths, &entries, cancel).await?;
            if removing {
                plan = plan.names("HEAD", None);
            } else if op.invocation().args().first().is_some_and(|arg| arg == "add") {
                let paths = safety::unmerged_in_index(&entries);
                questions.extend(safety::stage_question(repo, &paths, false).await?);
            }
            entries
        }
        Expect::Staged | Expect::Rename => {
            plan = plan.names("HEAD", shown.head.oid.as_deref());
            staged_entries(picked, paths, cancel).await?
        }
    };
    if expect != Expect::Rename {
        plan = plan.index(paths, entries);
        return Ok(Ready::write(op, plan));
    }
    let (from, to) = (&paths[0], &paths[1]);
    let vfs = Arc::clone(&core.services().vfs);
    let files = safety::stamps(&*vfs, repo, paths.to_vec()).await?;
    // Git would append the basename to a directory instead of restoring the old name.
    let directory = match files[to].as_ref().map(|s| s.kind) {
        Some(FileKind::Symlink) => is_directory(core, &to.under(&repo.paths().worktree), cancel).await?,
        kind => kind == Some(FileKind::Dir),
    };
    if directory {
        return Err(CmdError::user(format!("{} is a directory", to.label())));
    }
    let source = files[from].clone().ok_or_else(|| file_changed(from))?;
    let staged = entries.get(from).map(Vec::as_slice);
    let gitlink = matches!(staged, Some([entry]) if entry.stage == 0 && entry.mode == 0o160000);
    if source.kind == FileKind::Other || (source.kind == FileKind::Dir && !gitlink) {
        return Err(file_changed(from));
    }
    plan = plan.index(paths, entries).worktree(vfs, files);
    Ok(Ready::Write(Box::new((op, plan, Some(source)))))
}

async fn bind(
    core: &AsyncCx,
    picked: &Picked,
    current: &RepoSnapshot,
    action: &mut Action,
    cancel: &CancelToken,
) -> Result<Vec<Ready>, CmdError> {
    let (repo, shown) = (&picked.repo, &picked.snapshot);
    let vfs = Arc::clone(&core.services().vfs);
    let worktree = &repo.paths().worktree;
    let steps = std::mem::take(&mut action.steps);
    let mut ready = Vec::with_capacity(steps.len());
    for step in steps {
        match step {
            Step::All(stage) => {
                let guard = Plan::new("check it and try again");
                let (plan, changes, paths) = guard.all_changes(core, repo, stage).await?;
                let (head, records) = &*changes;
                let staged = records.iter().any(|(e, _)| safety::staged(e) || intent_to_add(e));
                let unstaged = records.iter().any(|(e, _)| safety::unstaged(e));
                let conflicts = safety::unmerged_in_status(&changes);
                if let Some(untracked) = stage {
                    if !unstaged {
                        continue;
                    }
                    if let Some(question) = safety::stage_question(repo, &conflicts, true).await? {
                        action.questions.push(question);
                    } else if shown.staged.truncated || current.staged.truncated || staged {
                        action.questions.push("Stage all changes? ".to_owned());
                    }
                    ready.push(Ready::write(WriteOp::stage_all(untracked), plan));
                    continue;
                }
                if !staged && conflicts.is_empty() {
                    continue;
                }
                if shown.unstaged.truncated || current.unstaged.truncated || unstaged {
                    action.questions.push("Unstage all changes? ".to_owned());
                }
                let (op, plan) = match head.commit {
                    Some(_) => {
                        let kind = crate::rebase::sequence_kind(repo).await?;
                        (
                            WriteOp::unstage_all(kind == Some(SequenceKind::Merge)),
                            plan.sequence(kind),
                        )
                    }
                    None => (WriteOp::unstage(&paths, true), plan),
                };
                ready.push(Ready::write(op, plan));
            }
            Step::Write(op, expect) => {
                ready.push(bind_write(core, picked, *op, expect, &mut action.questions, cancel).await?);
            }
            Step::Restore(paths) => {
                use crate::stash_cleanup::{matching_on_disk, parents};

                let mut entries = staged_entries(picked, &paths, cancel).await?;
                // Restoring a missing path can also overwrite a file in place of a parent directory.
                let mut check = paths.clone();
                check.extend(paths.iter().flat_map(parents));
                let mut stamps = safety::stamps(&*vfs, repo, check).await?;
                let blocked = |p: &RepoPath| {
                    parents(p).any(|dir| {
                        stamps[&dir]
                            .as_ref()
                            .is_some_and(|s| s.kind != FileKind::Dir || s.is_link())
                    })
                };
                // A staged deletion can have an ignored replacement. Index flags can hide binary edits.
                let present: Vec<_> = entries
                    .keys()
                    .filter(|p| stamps[*p].is_some() && !blocked(p))
                    .cloned()
                    .collect();
                let hashes = matching_on_disk(repo, &*vfs, &present, &entries).await?;
                let (restore, keep): (Vec<_>, Vec<_>) = paths.into_iter().partition(|p| {
                    hashes.contains_key(p) || (!entries.contains_key(p) && stamps[p].is_none() && !blocked(p))
                });
                let plan = Plan::new("check it and try again").names("HEAD", shown.head.oid.as_deref());
                if !keep.is_empty() {
                    let kept = keep
                        .iter()
                        .filter_map(|p| Some((p.clone(), entries.remove(p)?)))
                        .collect();
                    ready.push(Ready::write(
                        WriteOp::unstage(&keep, false),
                        plan.clone().index(&keep, kept),
                    ));
                }
                if !restore.is_empty() {
                    action.claims.extend(restore.iter().map(|p| p.under(worktree)));
                    let op = WriteOp::on_paths(
                        Classes::INDEX | Classes::WORKTREE,
                        &["restore", "--source=HEAD", "--staged", "--worktree"],
                        &restore,
                    );
                    let guarded: BTreeSet<_> = restore
                        .iter()
                        .cloned()
                        .chain(restore.iter().flat_map(parents))
                        .collect();
                    stamps.retain(|p, _| guarded.contains(p));
                    let plan = plan.index(&restore, entries.clone()).restoring(
                        Arc::clone(&vfs),
                        stamps,
                        hashes,
                        entries,
                    );
                    ready.push(Ready::write(op, plan));
                }
            }
            Step::Delete { paths, files } => {
                let entries = staged_entries(picked, &paths, cancel).await?;
                let stamps = safety::stamps(&*vfs, repo, paths.clone()).await?;
                let now = repo
                    .diff_now(false, &paths, cancel.clone())
                    .await
                    .map_err(sections::git_error)?;
                let exist: FxHashSet<_> = files.iter().collect();
                let find = files_by_path(&now, paths.len());
                for path in &paths {
                    let present = exist.contains(path);
                    if !entries.contains_key(path)
                        || stamps[path].is_some() != present
                        || find(path).is_some_and(|(_, f)| present || f.status != FileStatus::Deleted)
                    {
                        return Err(file_changed(path));
                    }
                }
                // Status and diff both trust assume-unchanged. As for a visible unstaged
                // edit, remove only the index entry if the file holds different bytes.
                let matching = crate::stash_cleanup::matching_on_disk(repo, &*vfs, &files, &entries).await?;
                let (untrack, delete): (Vec<_>, Vec<_>) = paths
                    .iter()
                    .cloned()
                    .partition(|path| exist.contains(path) && !matching.contains_key(path));
                if !untrack.is_empty() {
                    action
                        .questions
                        .push(files_question("Discard staged changes in", &untrack));
                }
                if !delete.is_empty() {
                    action.questions.push(files_question("Delete", &delete));
                }
                let plan = Plan::new("check it and try again")
                    .names("HEAD", shown.head.oid.as_deref())
                    .index(&paths, entries)
                    .worktree(Arc::clone(&vfs), stamps.clone());
                ready.push(Ready::write(out_of_index(&paths), plan));
                let stamps: Stamps = stamps
                    .into_iter()
                    .filter(|(path, _)| matching.contains_key(path))
                    .collect();
                if !stamps.is_empty() {
                    let removal = Removal {
                        files: stamps.keys().map(|file| file.under(worktree)).collect(),
                        ..Removal::default()
                    };
                    action.claims.extend(removal.files.iter().cloned());
                    ready.push(Ready::Remove(removal, stamps));
                }
            }
            Step::Remove(removal) => {
                let files = removal
                    .files
                    .iter()
                    .map(|p| crate::diff_buffer::repo_path(repo, p))
                    .collect::<Result<_, _>>()?;
                let stamps = safety::stamps(&*vfs, repo, files).await?;
                ready.push(Ready::Remove(removal, stamps));
            }
            Step::MakeDir(dir) => ready.push(Ready::MakeDir(dir)),
            Step::Patch(change, of, target) => ready.push(Ready::Patch(change, of, target)),
            // Already expanded to individual files.
            Step::Untracked(_) => {}
        }
    }
    Ok(ready)
}

/// Earlier unstaged discards in the same selection. Removing whole hunks leaves the other
/// hunks' index ranges and line counts unchanged, which is all the overlap check needs.
#[derive(Default)]
struct Discards {
    files: FxHashSet<RepoPath>,
    hunks: FxHashMap<RepoPath, Vec<usize>>,
}

impl Discards {
    fn project(&self, shown: &DiffSet, later: &mut DiffSet) -> CmdResult {
        later.files.retain(|f| !self.files.contains(&f.path));
        for (path, hunks) in &self.hunks {
            if later.file(path).is_none() {
                continue;
            }
            let (index, mut gone) = shown
                .file(path)
                .and_then(|(_, file)| later.same_hunks(file, hunks))
                .ok_or_else(|| file_changed(path))?;
            gone.sort_unstable();
            gone.dedup();
            for h in gone.into_iter().rev() {
                later.files[index].hunks.remove(h);
            }
        }
        later
            .files
            .retain(|file| !file.hunks.is_empty() || !self.hunks.contains_key(&file.path));
        Ok(())
    }
}

/// Build every patch before writing. A patch that depends on an earlier step is checked against
/// the projected changes now and rebuilt from the actual files when its turn comes.
async fn preflight(
    core: &AsyncCx,
    picked: &Picked,
    steps: Vec<Ready>,
    cancel: &CancelToken,
) -> Result<Vec<Ready>, CmdError> {
    let repo = &picked.repo;
    let multiple = steps.len() > 1;
    let mut ready = Vec::with_capacity(steps.len());
    let mut touched = FxHashSet::default();
    let mut discarded = Discards::default();
    for step in steps {
        match step {
            Ready::Patch(change, of, target) => {
                let diff =
                    sections::diff_of(&picked.snapshot, change).ok_or_else(|| CmdError::user("No diff"))?;
                let paths = names_of(diff, of.files());
                let dependent = paths.iter().any(|path| touched.contains(path));
                let writes = prepare_patch(core, picked, change, &of, target, &discarded, cancel).await?;
                if multiple {
                    for write in &writes {
                        if let Ready::Write(write) = write {
                            write.1.check(repo).await?;
                        }
                    }
                }
                if change == Change::Unstaged
                    && target == Target::WorkTree
                    && let PatchOf::Hunks(index, hunks) = &of
                {
                    discarded
                        .hunks
                        .insert(diff.files[*index].path.clone(), hunks.clone());
                }
                touched.extend(paths);
                if dependent {
                    ready.push(Ready::Patch(change, of, target));
                } else {
                    ready.extend(writes);
                }
            }
            Ready::Write(write) => {
                let (op, plan, _) = &*write;
                if multiple {
                    plan.check(repo).await?;
                }
                if op.invocation().classes().contains(Classes::WORKTREE) {
                    discarded.files.extend(op.touched().iter().cloned());
                }
                touched.extend(op.touched().iter().cloned());
                ready.push(Ready::Write(write));
            }
            Ready::Remove(removal, stamps) => {
                let mut plan = Plan::new("check it and try again");
                if removal.untracked.is_some() {
                    // A host's listing also depends on the index that supplied it.
                    let listed = Arc::new((Arc::clone(&picked.snapshot), removal.files.clone()));
                    let cancel = cancel.clone();
                    plan = plan.also(move |repo| {
                        let listed = Arc::clone(&listed);
                        let cancel = cancel.clone();
                        Box::pin(async move {
                            repo.check_untracked(&listed.0, &listed.1, cancel)
                                .await
                                .map_err(sections::git_error)
                        })
                    });
                }
                deletion_stats(core, &repo.paths().worktree, &removal.files, []).await?;
                plan.worktree(Arc::clone(&core.services().vfs), stamps.clone())
                    .check(repo)
                    .await?;
                ready.push(Ready::Remove(removal, stamps));
            }
            Ready::MakeDir(dir) => ready.push(Ready::MakeDir(dir)),
        }
    }
    Ok(ready)
}

/// A staged diff can predate the snapshot's HEAD even when the index is unchanged.
async fn prepare_patch(
    core: &AsyncCx,
    picked: &Picked,
    change: Change,
    of: &PatchOf,
    target: Target,
    discarded: &Discards,
    cancel: &CancelToken,
) -> Result<Vec<Ready>, CmdError> {
    let repo = &picked.repo;
    let shown = Arc::clone(&picked.snapshot);
    let diff = sections::diff_of(&shown, change).ok_or_else(|| CmdError::user("No diff"))?;
    let paths = names_of(diff, of.files());
    if paths.is_empty() {
        return Err(CmdError::user("No file selected"));
    }
    let staged = change == Change::Staged;
    let mut files = Plan::new("check it and try again");
    if target != Target::Index {
        let vfs = Arc::clone(&core.services().vfs);
        let stamps = safety::stamps(&*vfs, repo, paths.clone()).await?;
        files = files.worktree(vfs, stamps);
    }
    let entries = safety::index_entries(repo, &paths).await?;
    // Status and the diff may have arrived in different refreshes.
    let unchanged = shown_index(&shown, &paths).is_some_and(|was| was == entries)
        && check_sources(diff, staged, &paths, &entries).is_ok();
    if !unchanged && matches!(of, PatchOf::Files(_) | PatchOf::Part(..)) {
        return Err(file_changed(&paths[0]));
    }
    let now = if !staged && target == Target::Index && unchanged && !diff.truncated && picked.query.is_none()
    {
        Arc::clone(&shown.unstaged)
    } else {
        Arc::new(of.read(picked, diff, staged, cancel).await?)
    };
    check_sources(&now, staged, &paths, &entries)?;
    // Both diffs and the eventual write must agree on the same index entries.
    let mut on_top = if staged && target != Target::Index {
        let later = repo
            .diff_now(false, &paths, cancel.clone())
            .await
            .map_err(sections::git_error)?;
        check_sources(&later, false, &paths, &entries)?;
        later
    } else {
        DiffSet::default()
    };
    if staged {
        discarded.project(&shown.unstaged, &mut on_top)?;
    }
    let mut plan = files.clone().index(&paths, entries);
    if staged && target != Target::WorkTree {
        plan = plan.names("HEAD", shown.head.oid.as_deref());
    }
    let of = of.clone();
    let (in_index, in_files) = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            let shown = sections::diff_of(&shown, change).ok_or_else(|| CmdError::user("No diff"))?;
            let of = of.again(shown, &now)?;
            let patches = PatchBuilder::new(&now);
            let build = |builder: &PatchBuilder<'_>, reverse| {
                of.build(builder, reverse)
                    .map_err(|err| CmdError::user(err.to_string()))
            };
            let in_index = (target != Target::WorkTree)
                .then(|| build(&patches, staged))
                .transpose()?;
            let in_files = (target != Target::Index)
                .then(|| build(&patches.undoing_below(&on_top), true))
                .transpose()?;
            Ok::<_, CmdError>((in_index, in_files))
        })
        .await??;
    let apply_args = |mut args: ApplyArgs| {
        if let Some(query) = &picked.query {
            args.context = crate::extras::apply_args(&query.args, false).context;
        }
        args
    };
    let mut ready = Vec::with_capacity(2);
    let mut worktree = plan.clone();
    if let Some(patch) = in_index {
        let args = if staged {
            ApplyArgs::unstage()
        } else {
            ApplyArgs::stage()
        };
        let op = WriteOp::apply(patch, apply_args(args)).map_err(|err| CmdError::user(err.to_string()))?;
        ready.push(Ready::write(op, plan));
        // The first apply changes the index. The work-tree patch still needs the same files.
        worktree = files;
    }
    if let Some(patch) = in_files {
        let op = WriteOp::apply(patch, apply_args(ApplyArgs::discard()))
            .map_err(|err| CmdError::user(err.to_string()))?;
        ready.push(Ready::write(op, worktree));
    }
    Ok(ready)
}

fn claim_all(ed: &mut Editor, paths: &[PathBuf]) {
    let now = SystemTime::now();
    for path in paths {
        claim(ed, path, Claimant::Git, now);
    }
}

/// A render may have moved the sections while the user answered.
fn begin(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    picked: &Picked,
    plan: &Action,
    rows: Rc<[PendingRow]>,
    prepared: Option<PendingPoint>,
) -> Option<u64> {
    let ed = cx.editor();
    claim_all(ed, &plan.claims);
    ed.flush(picked.buf);
    if picked.from_region {
        ned_core::select::ops::deactivate(ed, inv.view);
    }
    if picked.marked
        && let Some(buffer) = ed.buffers.get_mut(picked.buf)
    {
        let ids: Vec<_> = picked.keys.iter().map(|key| key.id).collect();
        marks::unmark_ids(buffer, &ids);
    }
    let buffer = ed.buffers.get(picked.buf)?;
    let point = if let Some(state) = buffer.ext.get::<SectionState>() {
        point_successor(state.table(), inv.view, picked, plan)
    } else {
        prepared
    };
    let item = point.and_then(|p| match p.target {
        Successor::Section(key) => sections::section_item(buffer, key),
        Successor::List(_) => None,
    });
    let local = sections::dim(ed, picked.buf, rows, point);
    if let Some(item) = item {
        ned_core::list::grammar::goto_item(cx, inv.view, picked.buf, item);
    }
    local
}

fn leaving(table: &IdentityTable, picked: &Picked, lists: Option<&[&str]>) -> Option<(u32, u32)> {
    let first = table.find(picked.keys.first()?.id)?;
    let Some(lists) = lists else {
        return Some((first, table.find(picked.keys.last()?.id)?));
    };
    let mut top = first;
    while let Some(parent) = table.get(top)?.parent.filter(|&p| p != 0) {
        top = parent;
    }
    lists.contains(&&*table.get(top)?.ty).then_some((top, top))
}

/// Until the receiving list exists, keep point on the first departing section.
fn point_successor(
    table: &IdentityTable,
    view: ViewId,
    picked: &Picked,
    plan: &Action,
) -> Option<PendingPoint> {
    let PointMove::Successor(receiving) = plan.point else {
        return None;
    };
    let (first, last) = leaving(table, picked, plan.dim)?;
    let target = successor(table, first, last, receiving)?;
    let placed = match target {
        Successor::Section(key) => key,
        Successor::List(_) => table.get(first)?.key,
    };
    Some(PendingPoint { view, placed, target })
}

fn other_list(ty: &str) -> Option<&'static str> {
    match ty {
        "staged" => Some("unstaged"),
        "unstaged" => Some("staged"),
        _ => None,
    }
}

fn successor(
    table: &IdentityTable,
    first: u32,
    last: u32,
    receiving: Option<&'static str>,
) -> Option<Successor> {
    let (mut first, mut last) = (first, last);
    loop {
        let node = table.get(first)?;
        if first == last
            && let Some(other) = other_list(&node.ty)
        {
            let shown = table
                .get(0)?
                .children
                .iter()
                .find_map(|&n| table.get(n).filter(|n| &*n.ty == other));
            if let Some(list) = shown {
                return Some(Successor::Section(list.key));
            }
            if receiving == Some(other) {
                return Some(Successor::List(other));
            }
        }
        let parent = node.parent?;
        let siblings = &table.get(parent)?.children;
        let after = table.get(last)?.index as usize + 1;
        let next = siblings
            .get(after)
            .or_else(|| (node.index as usize).checked_sub(1).and_then(|i| siblings.get(i)));
        if let Some(&found) = next {
            return Some(Successor::Section(table.get(found)?.key));
        }
        if parent == 0 {
            return None;
        }
        first = parent;
        last = parent;
    }
}

#[derive(Default)]
struct Completed {
    deleted: usize,
    details: Vec<String>,
}

/// Keep sections dimmed until a render reflects the last write.
async fn finish(
    core: AsyncCx,
    inv: Invocation,
    picked: Picked,
    steps: Vec<Ready>,
    local: Option<u64>,
    settle: Settle,
) {
    let changed_tracked = steps
        .iter()
        .any(|step| matches!(step, Ready::Write(_) | Ready::Patch(..)));
    // Held through the wip snapshot below, so that an apply started meanwhile writes after it.
    let turn = core
        .update(|cx| crate::repository::wip_mode::apply_turn(cx.editor(), &picked.repo))
        .ok()
        .flatten();
    let _turn = match &turn {
        Some(turn) => Some(turn.lock().await),
        None => None,
    };
    let mut done = Completed::default();
    let result = run_steps(&core, &picked, steps, &settle.claims, &mut done, &inv.cancel)
        .await
        .map_err(|err| {
            picked
                .repo
                .refresh(Scopes::STATUS | Scopes::UNSTAGED | Scopes::STAGED);
            if done.details.is_empty() {
                return err;
            }
            let progress = match done.deleted {
                0 => "Partly completed".to_owned(),
                1 => "1 file deleted".to_owned(),
                n => format!("{n} files deleted"),
            };
            CmdError::UserLiteral(format!("{err} — {progress} ({})", done.details.join(". ")).into())
        });
    let _ = core.update(|cx| match &result {
        Ok((write, generation)) => {
            if let Some(local) = local {
                sections::pending_ran(cx.editor(), picked.buf, local, *write, *generation);
            }
            if let Some(note) = &settle.note {
                cx.editor().message(note.as_str());
            }
        }
        Err(err) => {
            if let Some(local) = local {
                sections::pending_failed(cx.editor(), picked.buf, local);
            }
            if let Some(&target) = picked.keys.first() {
                sections::return_point(cx, picked.buf, inv.view, target);
            }
            cx.editor().report_error("git", err);
        }
    });
    // Settle before the WIP commits so they don't prolong dimming.
    if changed_tracked && result.is_ok() {
        crate::repository::wip_mode::after_apply(&core, &picked.repo, inv.command).await;
    }
}

/// Reclaim files after each step so reloads still identify Git after a long lock wait.
async fn run_steps(
    core: &AsyncCx,
    picked: &Picked,
    steps: Vec<Ready>,
    claims: &[PathBuf],
    done: &mut Completed,
    cancel: &CancelToken,
) -> Result<(u64, Generation), CmdError> {
    let repo = &picked.repo;
    let mut last = 0;
    let mut generation = Generation::default();
    let mut steps: VecDeque<Ready> = steps.into();
    while let Some(step) = steps.pop_front() {
        cancel.check()?;
        match step {
            Ready::Patch(change, of, target) => {
                let writes =
                    prepare_patch(core, picked, change, &of, target, &Discards::default(), cancel).await?;
                for write in writes.into_iter().rev() {
                    steps.push_front(write);
                }
                continue;
            }
            Ready::Write(write) => {
                core.read(|r| process_buffer::require_idle(r.editor(), picked.buf))??;
                let (op, plan, source) = *write;
                let completed = (!steps.is_empty()).then(|| describe(&op));
                let op = op.only_if(plan.still(repo));
                last = if let Some(source) = source {
                    let root = &repo.paths().worktree;
                    let from = op.touched()[0].under(root);
                    let to = op.touched()[1].under(root);
                    let mut visits = MoveVisits::default();
                    visits.check(core, &from, &to, cancel).await?;
                    crate::commit::move_file(core, repo, op, from, source, visits, cancel).await?
                } else {
                    process_buffer::run(core, repo, GitRun::Write(op)).await?.write
                };
                done.details.extend(completed);
            }
            Ready::Remove(removal, stamps) => {
                remove(core, repo, &removal, stamps, done, cancel).await?;
                if let Some(paths) = removal.untracked {
                    generation = repo.removed_untracked(paths).await.map_err(sections::git_error)?;
                } else {
                    let snapshot = repo
                        .refreshed(Scopes::STATUS)
                        .await
                        .map_err(sections::git_error)?;
                    last = last.max(snapshot.writes);
                    generation = snapshot.generation;
                }
            }
            Ready::MakeDir(dir) => {
                let vfs = Arc::clone(&core.services().vfs);
                vfs.create_dir_all(&dir)
                    .await
                    .map_err(|err| CmdError::user(format!("Cannot make {}: {err}", dir.display())))?;
            }
        }
        if !claims.is_empty() {
            core.update(|cx| claim_all(cx.editor(), claims))?;
        }
    }
    Ok((last, generation))
}

fn describe(op: &WriteOp) -> String {
    let inv = op.invocation();
    let args = inv.args();
    let action = match args.first().and_then(|arg| arg.to_str()) {
        Some("mv") => "moved",
        Some("add") => "staged",
        Some("apply" | "restore") if inv.classes().contains(Classes::WORKTREE) => "restored",
        Some("apply") if !args.iter().any(|a| a == "--reverse") => "staged",
        _ => "unstaged",
    };
    let names: Vec<_> = op.touched().iter().map(RepoPath::label).collect();
    format!("{action} {}", names.join(", "))
}

/// Since the listing, a checkout may have replaced a parent with a symlink or nested repository.
/// Read any additional stamps in the same request as the parent checks.
async fn deletion_stats<const N: usize>(
    core: &AsyncCx,
    worktree: &Path,
    files: &[PathBuf],
    extra: [&Path; N],
) -> Result<[Option<Stat>; N], CmdError> {
    let mut parents = BTreeSet::new();
    for file in files {
        let relative = file
            .strip_prefix(worktree)
            .ok()
            .filter(|p| {
                p.components().all(|c| {
                    matches!(c, std::path::Component::Normal(name)
                if !name.eq_ignore_ascii_case(std::ffi::OsStr::new(".git")))
                })
            })
            .ok_or_else(|| CmdError::user(format!("Invalid untracked path {}", file.display())))?;
        parents.extend(relative.ancestors().skip(1).filter(|p| !p.as_os_str().is_empty()));
    }
    let checks = parents
        .iter()
        .flat_map(|p| {
            let dir = worktree.join(p);
            [dir.join(".git"), dir]
        })
        .chain(extra.into_iter().map(Path::to_owned))
        .collect();
    let entries = safety::checked_stats(&*core.services().vfs, checks).await?;
    let count = parents.len() * 2;
    let (pairs, _) = entries[..count].as_chunks::<2>();
    for (i, parent) in parents.into_iter().enumerate() {
        if !matches!(pairs.get(i), Some([Err(err), Ok(dir)]) if err.kind() == io::ErrorKind::NotFound && dir.kind == FileKind::Dir)
        {
            return Err(CmdError::user(format!(
                "Directory changed before deletion: {}",
                parent.display()
            )));
        }
    }
    let mut stamps = [const { None }; N];
    for (stamp, entry) in stamps.iter_mut().zip(entries.into_iter().skip(count)) {
        *stamp = if_present(entry)
            .map_err(|err| CmdError::UserLiteral(format!("Cannot look at the files: {err}").into()))?;
    }
    Ok(stamps)
}

async fn remove(
    core: &AsyncCx,
    repo: &RepoHandle,
    removal: &Removal,
    stamps: Stamps,
    done: &mut Completed,
    cancel: &CancelToken,
) -> CmdResult {
    let _interrupt = core.keep_interruptible(cancel);
    let vfs = &core.services().vfs;
    let root = &repo.paths().worktree;
    let index = repo.paths().git_dir.join("index");
    let names: Vec<_> = stamps.keys().cloned().collect();
    for batch in names.chunks(256) {
        let mut checked = None;
        for (i, name) in batch.iter().enumerate() {
            cancel.check()?;
            let path = name.under(root);
            let files = std::slice::from_ref(&path);
            // Git replaces the index atomically. A slow unlink can let another writer
            // stage the next file, replace a parent or save new contents under its name.
            let read = || deletion_stats(core, root, files, [index.as_path(), path.as_path()]);
            let [before, mut leaf] = cancellable(cancel, read()).await??;
            let reusable = before
                .as_ref()
                .is_none_or(|s| s.kind == FileKind::File && s.tells_apart());
            if i == 0 || !reusable || checked != before {
                let names = if reusable {
                    &batch[i..]
                } else {
                    std::slice::from_ref(name)
                };
                let entries = repo
                    .index_entries(names, cancel.clone())
                    .await
                    .map_err(sections::git_error)?;
                if let Some(tracked) = entries.keys().next() {
                    return Err(file_changed(tracked));
                }
                let [after, current] = cancellable(cancel, read()).await??;
                if before != after {
                    return Err(file_changed(name));
                }
                checked = after;
                leaf = current;
            }
            if leaf != stamps[name] {
                return Err(file_changed(name));
            }
            cancel.check()?;
            if leaf.is_none() {
                continue;
            }
            match vfs.remove_file(&path).await {
                Ok(()) => {
                    done.deleted += 1;
                    if done.deleted <= 3 {
                        done.details.push(format!("deleted {}", name.label()));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(CmdError::user(format!("Cannot delete {}: {err}", path.display()))),
            }
        }
    }
    for dir in emptied(removal) {
        cancel.check()?;
        // A replacement file or a directory with ignored files stays.
        let _ = vfs.remove_empty_dir(&dir).await;
    }
    // Quit can arrive during the final unlink. Report it after recording what was removed.
    cancel.check()?;
    Ok(())
}

fn emptied(removal: &Removal) -> Vec<PathBuf> {
    let mut dirs: BTreeSet<PathBuf> = removal.dirs.iter().cloned().collect();
    for file in &removal.files {
        for dir in file.ancestors().skip(1) {
            if !removal.dirs.iter().any(|root| dir.starts_with(root)) {
                break;
            }
            dirs.insert(dir.to_path_buf());
        }
    }
    let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    dirs
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, &str, AsyncRun); 8] = [
        (
            "git.stage",
            "In a git buffer (`git.status_dwim`): stage the change at point: a file, a hunk, the lines of \
             the region or a whole list.\n\nWith marks \
             (`git.mark`), on the marked sections, else on the sections the region selects.",
            |core, inv, _| Box::pin(act(core, inv, Verb::Stage)),
        ),
        (
            "git.stage_intent_to_add",
            "In a git buffer (`git.status_dwim`): stage the change at point as `git.stage` does, the \
             untracked files as intent to add only (`git add -N`): tracked, their content not staged.",
            |core, inv, _| Box::pin(act(core, inv, Verb::StageIntent)),
        ),
        (
            "git.stage_all",
            "In a git buffer (`git.status_dwim`): stage every change to tracked files.",
            |core, inv, _| Box::pin(act(core, inv, Verb::StageAll)),
        ),
        (
            "git.stage_all_untracked",
            "In a git buffer (`git.status_dwim`): stage every change, untracked files too.",
            |core, inv, _| Box::pin(act(core, inv, Verb::StageAllUntracked)),
        ),
        (
            "git.unstage",
            "In a git buffer (`git.status_dwim`): unstage the change at point: a file, a hunk, the lines \
             of the region or a whole list.\n\nWith marks \
             (`git.mark`), on the marked sections, else on the sections the region selects.",
            |core, inv, _| Box::pin(act(core, inv, Verb::Unstage)),
        ),
        (
            "git.unstage_all",
            "In a git buffer (`git.status_dwim`): unstage every staged change.",
            |core, inv, _| Box::pin(act(core, inv, Verb::UnstageAll)),
        ),
        (
            "git.discard",
            "In a Git buffer (`git.status_dwim`), discard changes from the work tree and, for staged \
             changes, the index. This deletes untracked files.\n\nOn a stash row, use `git.stash_drop` \
             even if files are marked. Elsewhere, marked files and hunks take priority over marked stashes. \
             With no marks, use the region or the section at point. On the Stashes heading with no marks \
             or selection, ask before dropping all stashes.",
            |core, inv, args| Box::pin(discard_at_point(core, inv, args)),
        ),
        (
            "git.reverse",
            "In a git buffer (`git.status_dwim`): reverse the staged change at point in the work tree, \
             keeping it staged.\n\nWith marks \
             (`git.mark`), on the marked sections, else on the sections the region selects.",
            |core, inv, _| Box::pin(act(core, inv, Verb::Reverse)),
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&["git-page"]),
            name,
            doc,
            Handler::Async(run),
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_git::parse::status_v2::{Rename, SubmoduleState};

    use super::*;

    #[test]
    fn stopping_a_discard_ends_its_wait_for_the_host() {
        use futures_util::future::BoxFuture;
        use ned_app::assemble::ServiceOverrides;
        use ned_app::headless::{Harness, HarnessOpts};
        use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};
        use tokio::sync::Notify;

        struct HeldListing {
            inner: Arc<dyn Vfs>,
            reply: Arc<Notify>,
        }

        impl Vfs for HeldListing {
            fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
                self.inner.read(p)
            }
            fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
                self.inner.stat(p)
            }
            fn lstat_many_checked(
                &self,
                _: Vec<PathBuf>,
            ) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
                Box::pin(async move {
                    self.reply.notified().await;
                    Ok(vec![Err(io::ErrorKind::NotFound.into())])
                })
            }
            fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
                self.inner.list_dir(p)
            }
            fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
                self.inner.create_dir_all(p)
            }
            fn save(
                &self,
                p: &Path,
                data: Bytes,
                request: &SaveRequest,
            ) -> BoxFuture<'_, io::Result<SavedFile>> {
                self.inner.save(p, data, request)
            }
        }

        let reply = Arc::new(Notify::new());
        let held = Arc::clone(&reply);
        let mut h = Harness::new(HarnessOpts {
            services: ServiceOverrides {
                vfs: Some(Arc::new(move |inner| {
                    Arc::new(HeldListing {
                        inner,
                        reply: Arc::clone(&held),
                    })
                })),
                ..ServiceOverrides::default()
            },
            ..HarnessOpts::default()
        })
        .expect("a harness");
        for answers in [false, true] {
            let reply = Arc::clone(&reply);
            let stopped = h.run("discard", |core| async move {
                let cancel = CancelToken::detached();
                let files = vec![RepoPath::from("new/a.txt")];
                let mut checking = std::pin::pin!(still_files(
                    &core,
                    &cancel,
                    Path::new("/ssh:example:/repo"),
                    files
                ));
                assert!(futures_util::poll!(&mut checking).is_pending());
                cancel.cancel();
                if answers {
                    reply.notify_one();
                }
                futures_util::poll!(&mut checking)
            });
            assert!(
                matches!(stopped, Some(std::task::Poll::Ready(Err(CmdError::Cancelled)))),
                "quit wins even if the host answers at the same time: {stopped:?}"
            );
        }
    }

    fn tracked(index: Code, worktree: Code) -> StatusEntry {
        StatusEntry {
            path: RepoPath::from("f"),
            change: Status::Tracked {
                index,
                worktree,
                submodule: None,
                modes: [0; 3],
                oids: [String::new(), String::new()],
                rename: (index == Code::Renamed).then(|| Rename {
                    from: RepoPath::from("old"),
                    copy: false,
                    score: 100,
                }),
            },
        }
    }

    #[test]
    fn files_are_discarded_by_their_kind_of_change_as_magit_does() {
        use Code::{Added, Copied, Deleted, Modified, Renamed, TypeChanged, Unmodified};
        let staged = |x, y| fate(Change::Staged, &tracked(x, y), false);
        let unstaged = |x, y| fate(Change::Unstaged, &tracked(x, y), false);
        assert_eq!(staged(Modified, Unmodified), Fate::Patch);
        assert_eq!(staged(Modified, Modified), Fate::Patch);
        assert_eq!(staged(Modified, Deleted), Fate::IndexOnly);
        assert_eq!(staged(Added, Modified), Fate::Untrack, "AM becomes untracked");
        assert_eq!(staged(Copied, Modified), Fate::Untrack);
        assert_eq!(
            staged(Added, Unmodified),
            Fate::Delete,
            "a staged new file is deleted"
        );
        assert_eq!(staged(Added, Deleted), Fate::Delete);
        assert_eq!(staged(Deleted, Unmodified), Fate::Resurrect);
        assert_eq!(staged(Renamed, Modified), Fate::Rename);
        assert_eq!(staged(TypeChanged, Unmodified), Fate::Keep("type change"));
        assert_eq!(
            fate(Change::Staged, &tracked(Modified, Unmodified), true),
            Fate::Restore
        );
        assert_eq!(
            fate(Change::Staged, &tracked(Modified, Modified), true),
            Fate::Binary
        );
        assert_eq!(unstaged(Unmodified, Modified), Fate::Checkout);
        assert_eq!(unstaged(Added, Modified), Fate::Checkout);
        assert_eq!(unstaged(Unmodified, Deleted), Fate::Resurrect);
        assert_eq!(
            unstaged(Unmodified, Added),
            Fate::Keep("intent to add"),
            "an intent-to-add file is never checked out"
        );
        let mut module = tracked(Added, Unmodified);
        if let Status::Tracked { submodule, .. } = &mut module.change {
            *submodule = Some(SubmoduleState {
                commit_changed: false,
                modified: false,
                untracked: false,
            });
        }
        assert_eq!(fate(Change::Staged, &module, false), Fate::Submodule);
        assert!(intent_to_add(&tracked(Unmodified, Added)));
        assert!(!intent_to_add(&tracked(Added, Unmodified)));
        let conflict = StatusEntry {
            path: RepoPath::from("c"),
            change: Status::Unmerged {
                codes: [Modified, Modified],
                submodule: None,
                stages: Vec::new(),
            },
        };
        assert_eq!(fate(Change::Unstaged, &conflict, false), Fate::Conflict);
    }

    #[test]
    fn deleting_files_removes_the_directories_they_leave_empty_deepest_first() {
        let removal = Removal {
            files: vec![
                PathBuf::from("/r/tmp/sub/deep/one"),
                PathBuf::from("/r/tmp/two"),
                PathBuf::from("/r/top.txt"),
            ],
            dirs: vec![PathBuf::from("/r/tmp/")],
            ..Removal::default()
        };
        assert_eq!(
            emptied(&removal),
            vec![
                PathBuf::from("/r/tmp/sub/deep"),
                PathBuf::from("/r/tmp/sub"),
                PathBuf::from("/r/tmp"),
            ],
            "never the worktree or a directory outside the ones deleted"
        );
    }

    #[test]
    fn reapplying_lines_checks_the_worktree_at_the_shifted_index_range() {
        let diff = |body: &str| {
            ned_git::parse::diff::parse(&Bytes::from(format!("diff --git f f\n--- f\n+++ f\n{body}")))
        };
        let staged = diff("@@ -8,4 +12,4 @@\n a\n-b\n+B\n c\n-d\n+D\n");
        let work = |body: &str| diff(&format!("@@ -1 +1,2 @@\n+extra\n x\n@@ -12,4 +13,4 @@\n{body}"));
        let part = PatchOf::Region(0, 0, RegionLines::Body(1..3));
        for last in [" D\n", "-D\n+d\n"] {
            let patch = part
                .reapply(&staged, &work(&format!(" a\n-B\n+b\n c\n{last}")))
                .unwrap();
            let patch = std::str::from_utf8(&patch).unwrap();
            assert!(patch.contains("@@ -13,4 +13,4 @@\n a\n-b\n+B\n c\n"), "{patch}");
            assert!(!patch.contains("+D"), "{patch}");
        }
        assert!(part.reapply(&staged, &work(" a\n-B\n+other\n c\n D\n")).is_err());
    }

    #[test]
    fn a_cut_diff_can_select_a_complete_file_but_cannot_supply_the_patch() {
        let file = "diff --git a a\nindex 1111..2222 100644\n--- a\n+++ a\n@@ -1 +1 @@\n-x\n+y\n";
        let raw = Bytes::from(format!("{file}diff --git b b\n--- b\n+++ b\n@@ -1 +1 @@\n-x\n"));
        let shown = ned_git::parse::diff::captured(&raw, true);
        let selected = PatchOf::Hunks(0, vec![0]);
        let mut snapshot = RepoSnapshot::default();
        snapshot.unstaged = Arc::new(shown.clone());
        let scope = Scope::Hunks(Change::Unstaged, 0, vec![0]);
        let steps = [Step::Patch(Change::Unstaged, selected.clone(), Target::Index)];
        assert!(complete(&snapshot, Some(&scope), &steps).is_ok());
        assert!(complete(&snapshot, Some(&Scope::List(Change::Unstaged)), &steps).is_err());
        assert!(selected.again(&shown, &shown).is_err());
        let now = ned_git::parse::diff::parse(&Bytes::from_static(file.as_bytes()));
        let matched = selected.again(&shown, &now).expect("the complete hunk");
        assert!(matched.build(&PatchBuilder::new(&now), false).is_ok());
        let changed = ned_git::parse::diff::parse(&Bytes::from(file.replace("+y", "+z")));
        assert!(selected.again(&shown, &changed).is_err());
    }
}
