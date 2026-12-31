// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git operations and queries. Editors announce files on stderr with [`EDITOR_MARKER`].
//! A command can leave the Write lane while editing only if Git does not hold `index.lock`.
//! An unclaimed editor session aborts the command.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use ned_base::Merge;
use ned_proc::{ExitInfo, ExitStatus};
use tokio::sync::oneshot;
use tokio_util::bytes::Bytes;

use crate::Scopes;
use crate::blobs::Entry;
use crate::cli::{GitOutput, Input, Invocation};
use crate::error::{GitError, PatchError};
use crate::parse::blame::{BlameBatch, BlameParser};
use crate::parse::diff::{self, DiffSet, DiffSplitter};
use crate::parse::log::{self, LogBatch, LogEntry, LogParser};
use crate::parse::progress::ProgressEvent;
use crate::parse::quoted_path::RepoPath;
use crate::parse::refs::{self, RefEntry};
use crate::repo::class::Classes;
use crate::repo::{EditorSession, EditorWait, ReadQuery, StreamDecoder, StreamQuery};

pub const EDITOR_MARKER: &str = "NED-EDITOR: OPEN ";

pub(crate) const EDITOR_TREE: &str = "NED-EDITOR: TREE ";

pub const EDITOR_CANCELLED: &str = "NED-EDITOR: CANCELLED";

/// The editor has returned control to Git, which can still run hooks.
pub const EDITOR_FINISHED: &str = "NED-EDITOR: FINISHED";

/// Start each marker with a newline in case Git left a partial line on stderr.
const EDITOR_PROTOCOL: &[u8] = b"NED-EDITOR: ";

/// Like Magit's sleeping editor, announce the file and wait for a reply.
/// Only `done` lets Git proceed. EOF must abort the edit too.
const SLEEPING_EDITOR: &str = concat!(
    r#"ned_editor() { "#,
    // Use Git's own index, including a locked or partial index on a remote host.
    // After OPEN, a concurrent writer may already be preparing the next commit.
    r#"case "$1" in */COMMIT_EDITMSG|COMMIT_EDITMSG) "#,
    r#"if test -n "$GIT_INDEX_FILE" && tree=$(git write-tree 2>/dev/null); then "#,
    r#"printf '\nNED-EDITOR: TREE %s\n' "$tree" >&2; fi;; esac; "#,
    r#"printf '\nNED-EDITOR: OPEN %s\n' "$1" >&2; IFS= read -r answer; "#,
    r#"printf '\nNED-EDITOR: FINISHED\n' >&2; case $answer in done) return 0;; "#,
    r#"cancel) printf '\nNED-EDITOR: CANCELLED\n' >&2;; "#,
    r#"'fail '*) printf 'ned: the edit session ended: %s\n' "${answer#fail }" >&2;; esac; "#,
    "return 1; }; ned_editor",
);

/// Strip editor protocol lines from stderr and report whether the user cancelled.
pub fn editor_lines(stderr: Bytes) -> (Bytes, bool) {
    if memchr::memmem::find(&stderr, EDITOR_PROTOCOL).is_none() {
        return (stderr, false);
    }
    let mut kept = Vec::with_capacity(stderr.len());
    let mut cancelled = false;
    for line in stderr.split_inclusive(|&b| b == b'\n') {
        let text = line.strip_suffix(b"\n").unwrap_or(line);
        if !text.starts_with(EDITOR_PROTOCOL) {
            kept.extend_from_slice(line);
            continue;
        }
        cancelled |= text == EDITOR_CANCELLED.as_bytes();
        // Drop the leading break only if it made an empty line.
        if kept == b"\n" || kept.ends_with(b"\n\n") {
            kept.pop();
        }
    }
    (Bytes::from(kept), cancelled)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Editor {
    /// ned's built-in sleeping editor, finished through the command's standard input.
    Sleeping,
    /// An external editor command (`ned-edit --wait`), which prints [`EDITOR_MARKER`] itself.
    Command(OsString),
}

impl Editor {
    pub fn git_editor(&self) -> OsString {
        match self {
            Editor::Sleeping => OsString::from(SLEEPING_EDITOR),
            Editor::Command(command) => command.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ApplyTarget {
    Index,
    Worktree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Conflicts {
    Fail,
    ThreeWay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ApplyArgs {
    pub target: ApplyTarget,
    pub reverse: bool,
    pub conflicts: Conflicts,
    /// The diff's context (`-U<n>`, else `diff.context`, else 3): `-C<n>`.
    pub context: u32,
    /// The diff ignored whitespace: `-C0`.
    pub ignore_whitespace: bool,
}

impl ApplyArgs {
    pub fn stage() -> Self {
        Self {
            target: ApplyTarget::Index,
            reverse: false,
            conflicts: Conflicts::Fail,
            context: 3,
            ignore_whitespace: false,
        }
    }

    pub fn unstage() -> Self {
        Self {
            reverse: true,
            ..Self::stage()
        }
    }

    pub fn discard() -> Self {
        Self {
            target: ApplyTarget::Worktree,
            reverse: true,
            ..Self::stage()
        }
    }

    pub fn argv(&self) -> Result<Vec<String>, PatchError> {
        if self.context == 0 && !self.ignore_whitespace {
            return Err(PatchError::NotEnoughContext);
        }
        let mut argv = vec!["apply".to_owned()];
        if self.reverse {
            argv.push("--reverse".into());
        }
        match self.target {
            ApplyTarget::Index => argv.push("--cached".into()),
            ApplyTarget::Worktree => {}
        }
        match self.conflicts {
            Conflicts::Fail => {}
            Conflicts::ThreeWay => argv.push("--3way".into()),
        }
        argv.push("-p0".into());
        argv.push(if self.ignore_whitespace {
            "-C0".into()
        } else {
            format!("-C{}", self.context)
        });
        argv.push("--ignore-space-change".into());
        argv.push("-".into());
        Ok(argv)
    }

    fn classes(&self) -> Classes {
        match self.target {
            ApplyTarget::Index => Classes::INDEX,
            ApplyTarget::Worktree if self.conflicts == Conflicts::ThreeWay => {
                Classes::WORKTREE | Classes::INDEX
            }
            ApplyTarget::Worktree => Classes::WORKTREE,
        }
    }
}

#[derive(Debug)]
pub struct WriteOp {
    inv: Invocation,
    touched: Vec<RepoPath>,
    editor: Option<EditorRequest>,
    expected_stash: Option<Box<log::StashEntry>>,
    pub(crate) precondition: Option<Precondition>,
    expected: Box<Expected>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Expected {
    pub entry: Option<(PathBuf, Entry)>,
    /// Inner `None` requires the path to be absent from `HEAD`.
    pub head: Option<(PathBuf, Option<Arc<str>>)>,
}

#[derive(Debug)]
pub(crate) struct WriteParts {
    pub inv: Invocation,
    pub editor: Option<EditorRequest>,
    pub expected_stash: Option<Box<log::StashEntry>>,
    pub expected: Expected,
}

#[derive(Clone)]
pub(crate) struct Precondition(Arc<dyn Fn() -> BoxFuture<'static, Result<(), GitError>> + Send + Sync>);

impl Precondition {
    pub fn check(&self) -> BoxFuture<'static, Result<(), GitError>> {
        (self.0)()
    }
}

impl fmt::Debug for Precondition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Precondition")
    }
}

#[derive(Debug)]
pub(crate) struct EditorRequest {
    pub editor: Editor,
    pub opened: oneshot::Sender<EditorSession>,
}

/// Count each path and its separator. A Windows batch wrapper must fit alongside
/// Git's fixed arguments and the quoted paths on cmd's 8,191-character line.
fn within_path_budget() -> impl FnMut(&[u8]) -> bool {
    let budget = if ned_platform::RUNNING_ON_WINDOWS {
        6 * 1024
    } else {
        12 * 1024
    };
    let mut size = 0;
    move |arg| {
        size += if ned_platform::RUNNING_ON_WINDOWS {
            // In particular, each percent sign expands during cmd quoting.
            ned_platform::env::shell::ShellKind::Cmd
                .quote(&String::from_utf8_lossy(arg))
                .len()
                + 1
        } else {
            arg.len() + 3
        };
        size <= budget
    }
}

/// For commands without `--pathspec-from-file`, keep each path whole across batches.
pub fn path_batches<T: AsRef<std::ffi::OsStr>>(paths: &[T]) -> impl Iterator<Item = &[T]> {
    argument_batches(paths, std::slice::from_ref)
}

/// Count every argument belonging to an item, such as a ref and its push lease.
pub fn argument_batches<T, A: AsRef<std::ffi::OsStr>>(
    mut paths: &[T],
    args: impl Fn(&T) -> &[A],
) -> impl Iterator<Item = &[T]> {
    std::iter::from_fn(move || {
        if paths.is_empty() {
            return None;
        }
        let mut fits = within_path_budget();
        let count = paths
            .iter()
            .take_while(|p| args(p).iter().all(|arg| fits(arg.as_ref().as_encoded_bytes())))
            .count()
            .max(1);
        let (batch, rest) = paths.split_at(count);
        paths = rest;
        Some(batch)
    })
}

pub fn paths_fit<'a>(paths: impl Iterator<Item = &'a RepoPath>) -> bool {
    paths.map(RepoPath::as_bytes).all(within_path_budget())
}

pub(crate) fn path_args_fit(args: &[OsString]) -> bool {
    args.iter()
        .map(|arg| arg.as_encoded_bytes())
        .all(within_path_budget())
}

/// Preserve path bytes, including newlines and non-UTF-8 names.
pub fn path_input<'a>(paths: impl Iterator<Item = &'a RepoPath>) -> Bytes {
    let mut bytes = Vec::new();
    for path in paths {
        bytes.extend(path.as_bytes());
        bytes.push(0);
    }
    Bytes::from(bytes)
}

impl WriteOp {
    /// A rename affects status under both the old and new paths.
    pub fn apply(patch: Bytes, args: ApplyArgs) -> Result<Self, PatchError> {
        let files = diff::named_files(&patch);
        let inv = Invocation::new(args.classes(), args.argv()?).input(Input::Bytes(patch));
        Ok(Self::with_paths(inv, files))
    }

    /// Publish the affected scopes in `first` together before reading any others.
    #[must_use]
    pub fn refresh_first(mut self, first: Scopes) -> Self {
        self.inv.first = first & self.inv.classes().affected();
        self
    }

    /// Recheck before every Git start because the repository may change during a prompt or queue wait.
    #[must_use]
    pub fn only_if(
        mut self,
        check: impl Fn() -> BoxFuture<'static, Result<(), GitError>> + Send + Sync + 'static,
    ) -> Self {
        self.precondition = Some(Precondition(Arc::new(check)));
        self
    }

    /// Quit can still prevent a queued write or another lock attempt. Once Git is
    /// running, only the explicit process stop should signal it.
    pub fn cancel_before_start(mut self, quit: ned_base::CancelToken) -> Self {
        let guard = self.precondition.take();
        self.only_if(move || {
            let (guard, quit) = (guard.clone(), quit.clone());
            Box::pin(async move {
                if let Some(guard) = guard {
                    quit.check()?;
                    guard.check().await?;
                }
                quit.check().map_err(GitError::from)
            })
        })
    }

    pub fn stash_push(switches: &[String], paths: Option<&[RepoPath]>) -> Self {
        let classes = Classes::INDEX | Classes::WORKTREE | Classes::REFS;
        let mut argv = vec!["stash", "push"];
        argv.extend(switches.iter().map(String::as_str));
        match paths {
            Some(paths) => Self::on_paths(classes, &argv, paths),
            // With no file limit, stash uses its own :/ pathspec during cleanup.
            None => Self::raw(Invocation::new(classes, argv).pathspec_magic()),
        }
    }

    pub fn drop_stash(stash: &log::StashEntry) -> Self {
        let inv = Invocation::new(Classes::REFS, ["stash", "drop", &stash.selector]);
        let mut op = Self::raw(inv).refresh_first(Scopes::STASHES);
        op.expected_stash = Some(Box::new(stash.clone()));
        op
    }

    /// Explicitly deleting the user's stashes must run the same reference hooks as Git.
    pub fn clear_stashes(oid: &str) -> Self {
        let delete = ["update-ref", "--no-deref", "-d", "refs/stash", oid];
        Self::raw(Invocation::new(Classes::REFS, delete).user_command()).refresh_first(Scopes::STASHES)
    }

    pub fn stage(paths: &[RepoPath]) -> Self {
        Self::on_paths(Classes::INDEX, &["add", "-u"], paths)
    }

    pub fn stage_untracked(paths: &[RepoPath], intent_to_add: bool) -> Self {
        let args: &[&str] = if intent_to_add {
            &["add", "--intent-to-add"]
        } else {
            &["add"]
        };
        Self::on_paths(Classes::INDEX, args, paths)
    }

    pub fn stage_all(untracked: bool) -> Self {
        let mode = if untracked { "--all" } else { "-u" };
        Self::with_paths(Invocation::new(Classes::INDEX, ["add", mode, "."]), Vec::new())
    }

    /// Before the first commit, `restore --staged` has no `HEAD` to restore from.
    pub fn unstage(paths: &[RepoPath], unborn: bool) -> Self {
        let args: &[&str] = if unborn {
            // After another edit the staged version can differ from the working file.
            &["rm", "--cached", "--force"]
        } else {
            &["restore", "--staged"]
        };
        Self::on_paths(Classes::INDEX, args, paths)
    }

    /// The explicit pathspec limits reset to the index, keeping any operation in progress.
    pub fn unstage_all(merging: bool) -> Self {
        // Keep incoming additions and rename destinations visible to `add -u` during a merge.
        let args: &[&str] = if merging {
            &["reset", "-N", "HEAD", "--", "."]
        } else {
            &["reset", "HEAD", "--", "."]
        };
        Self::with_paths(Invocation::new(Classes::INDEX, args.iter().copied()), Vec::new())
    }

    pub fn discard(paths: &[RepoPath]) -> Self {
        Self::on_paths(Classes::WORKTREE | Classes::INDEX, &["restore"], paths)
            .refresh_first(Scopes::STATUS | Scopes::UNSTAGED)
    }

    /// Commits with paths, `--all`, `--include` or `--only` can hold `index.lock` while editing.
    pub fn commit(args: &[&str], editor: Editor) -> (Self, EditorWait) {
        let mut argv = vec!["commit"];
        argv.extend_from_slice(args);
        let classes = Classes::EDITOR | Classes::INDEX | Classes::REFS;
        let (op, wait) = Self::with_editor(Invocation::new(classes, argv), "GIT_EDITOR", editor);
        (
            op.refresh_first(Scopes::HEAD | Scopes::REFS | Scopes::STAGED | Scopes::STATUS | Scopes::LOGS),
            wait,
        )
    }

    /// `inv` must include [`Classes::EDITOR`]. A session can handle successive edits
    /// from the same Git process with [`EditorSession::accept_and_wait`].
    pub fn with_editor(inv: Invocation, var: &str, editor: Editor) -> (Self, EditorWait) {
        let inv = inv.env(var, Some(editor.git_editor())).input(Input::Open);
        let (opened, wait) = oneshot::channel();
        let op = Self {
            inv,
            touched: Vec::new(),
            editor: Some(EditorRequest { editor, opened }),
            expected_stash: None,
            expected: Box::default(),
            precondition: None,
        };
        (op, EditorWait::new(wait))
    }

    /// Refresh stale stat data so `status` and `diff` can skip hashing unchanged files.
    pub fn refresh_index() -> Self {
        Self::with_paths(
            Invocation::new(Classes::INDEX, ["update-index", "-q", "--refresh"]),
            Vec::new(),
        )
    }

    pub fn raw(inv: Invocation) -> Self {
        Self::with_paths(inv, Vec::new())
    }

    pub fn with_paths(inv: Invocation, touched: Vec<RepoPath>) -> Self {
        Self {
            inv,
            touched,
            editor: None,
            expected_stash: None,
            expected: Box::default(),
            precondition: None,
        }
    }

    /// The lane checks `from` before starting Git. The patch names both blobs so Git checks
    /// again under the index lock, protecting intervening writes.
    pub fn replacing_entry(path: &RepoPath, from: Entry, to: Option<&str>) -> Self {
        let patch = crate::patch::blob_swap(path, &from, to);
        let inv = Invocation::new(Classes::INDEX, ["apply", "--cached", "-"]).input(Input::Bytes(patch));
        let mut op = Self::with_paths(inv, vec![path.clone()]);
        op.expected.entry = Some((path.to_os_string().into(), from));
        op
    }

    /// The check runs just before Git starts. No lock covers both operations because
    /// `git commit` moves `HEAD` after releasing the index lock.
    #[must_use]
    pub fn expecting_head(mut self, path: &Path, blob: Option<Arc<str>>) -> Self {
        self.expected.head = Some((path.to_owned(), blob));
        self
    }

    pub fn sparse_checkout(classes: Classes, mut args: Vec<OsString>, dirs: &[String]) -> Self {
        let cone = !args.iter().any(|a| a == "--no-cone");
        args.push("--stdin".into());
        let mut input = Vec::new();
        for dir in dirs {
            if cone {
                input.extend_from_slice(RepoPath::from(dir.as_str()).label().as_bytes());
            } else {
                input.extend_from_slice(dir.as_bytes());
            }
            input.push(b'\n');
        }
        Self::raw(Invocation::new(classes, args).input(Input::Bytes(input.into())))
    }

    /// Requires `--pathspec-from-file` support for long selections.
    pub fn on_paths(classes: Classes, args: &[&str], paths: &[RepoPath]) -> Self {
        if !paths_fit(paths.iter()) {
            let argv = args
                .iter()
                .copied()
                .chain(["--pathspec-from-file=-", "--pathspec-file-nul"]);
            return Self::with_paths(
                Invocation::new(classes, argv).input(Input::Bytes(path_input(paths.iter()))),
                paths.to_vec(),
            );
        }
        let mut argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        argv.push("--".into());
        argv.extend(paths.iter().map(RepoPath::to_os_string));
        Self::with_paths(Invocation::new(classes, argv), paths.to_vec())
    }

    pub fn invocation(&self) -> &Invocation {
        &self.inv
    }

    pub fn touched(&self) -> &[RepoPath] {
        &self.touched
    }

    pub fn editor(&self) -> Option<&Editor> {
        self.editor.as_ref().map(|request| &request.editor)
    }

    pub(crate) fn into_parts(self) -> WriteParts {
        WriteParts {
            inv: self.inv,
            editor: self.editor,
            expected_stash: self.expected_stash,
            expected: *self.expected,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteOutcome {
    pub output: GitOutput,
    /// Reconciled once the snapshot's `writes` reaches this number.
    pub write: u64,
}

/// Receives a network command's progress, on the job's I/O thread.
pub type ProgressFn = Arc<dyn Fn(&ProgressEvent) + Send + Sync>;

/// Serialize per remote. Use a separate session so SSH uses ned's askpass helper.
/// `pull` also takes the Write lane.
#[derive(Clone, Debug)]
pub struct NetworkOp {
    inv: Invocation,
    remote: Option<String>,
    pub(crate) precondition: Option<Precondition>,
}

impl NetworkOp {
    #[must_use]
    pub fn only_if(
        mut self,
        check: impl Fn() -> BoxFuture<'static, Result<(), GitError>> + Send + Sync + 'static,
    ) -> Self {
        self.precondition = Some(Precondition(Arc::new(check)));
        self
    }

    pub fn fetch(remote: Option<&str>, args: &[&str]) -> Self {
        let mut argv = vec!["fetch", "--progress"];
        argv.extend_from_slice(args);
        if remote.is_some_and(|r| r.starts_with('-')) {
            argv.push("--");
        }
        argv.extend(remote);
        Self::new(Classes::NETWORK | Classes::REFS, argv, remote.unwrap_or_default())
    }

    pub fn push(remote: &str, refspecs: &[&str], args: &[&str]) -> Self {
        Self::push_to(remote, args, refspecs.iter().copied())
    }

    /// Use fully qualified names to distinguish branches from tags.
    pub fn delete_refs<'a>(remote: &'a str, refs: impl IntoIterator<Item = &'a str>) -> Self {
        // The delete option must precede the separator when the remote needs one.
        if remote.starts_with('-') {
            Self::push_to(remote, &["--delete"], refs.into_iter())
        } else {
            Self::push_to(remote, &[], std::iter::once("--delete").chain(refs))
        }
    }

    /// Refuse deletion if the remote ref has moved since the user saw it.
    pub fn delete_ref_at(remote: &str, name: &str, expected: &str) -> Self {
        let lease = format!("--force-with-lease={name}:{expected}");
        Self::push_to(remote, &[&lease, "--delete"], std::iter::once(name))
    }

    fn push_to<'a>(remote: &'a str, args: &[&'a str], targets: impl Iterator<Item = &'a str>) -> Self {
        let separator = remote.starts_with('-') && !args.ends_with(&["--"]);
        let argv = ["push", "-v", "--progress"]
            .into_iter()
            .chain(args.iter().copied())
            .chain(separator.then_some("--"))
            .chain([remote])
            .chain(targets);
        Self::new(Classes::NETWORK | Classes::REFS, argv, remote)
    }

    pub fn pull(remote: Option<&str>, merge_ref: Option<&str>, args: &[&str]) -> Self {
        let mut argv = vec!["pull", "--progress"];
        argv.extend_from_slice(args);
        if remote.is_some_and(|r| r.starts_with('-')) {
            argv.push("--");
        }
        argv.extend(remote);
        argv.extend(merge_ref);
        let classes =
            Classes::NETWORK | Classes::INDEX | Classes::WORKTREE | Classes::REFS | Classes::SEQUENCER;
        Self::new(classes, argv, remote.unwrap_or_default())
    }

    pub fn ls_remote(remote: &str) -> Self {
        Self::new(Classes::NETWORK, ["ls-remote", "--", remote], remote)
    }

    pub fn request_pull(remote: &str, start: &str, url: &str, end: &str) -> Self {
        Self::new(Classes::NETWORK, ["request-pull", start, url, end], remote)
    }

    pub fn foreach(args: Vec<OsString>) -> Self {
        Self {
            inv: Invocation::new(Classes::REFS | Classes::NETWORK, args)
                .user_command()
                .new_session(),
            remote: None,
            precondition: None,
        }
    }

    pub fn user_command(classes: Classes, args: Vec<OsString>) -> Self {
        let mut op = Self::raw("", classes, args);
        op.inv = op.inv.user_command();
        op
    }

    pub fn raw(remote: &str, classes: Classes, args: Vec<OsString>) -> Self {
        Self::new(classes | Classes::NETWORK, args, remote)
    }

    fn new<I, S>(classes: Classes, args: I, remote: &str) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            inv: Invocation::new(classes, args).new_session(),
            remote: Some(remote.to_owned()),
            precondition: None,
        }
    }

    pub fn remote(&self) -> &str {
        self.remote.as_deref().unwrap_or_default()
    }

    /// Foreach has its own queue (`None`), distinct even from fetch-all (`Some("")`).
    pub(crate) fn queue_key(&self) -> Option<&str> {
        self.remote.as_deref()
    }

    /// An empty name can affect all remotes. Module jobs leave the parent's tracking refs alone.
    pub(crate) fn remote_refs(&self) -> Option<&str> {
        let classes = self.inv.classes();
        if classes.contains(Classes::REFS)
            && !classes.contains(Classes::SUBMODULES)
            && (classes.lane() == crate::repo::class::Lane::Network
                || self.inv.args().first().is_some_and(|a| a == "pull"))
        {
            self.queue_key()
        } else {
            None
        }
    }

    pub fn invocation(&self) -> &Invocation {
        &self.inv
    }
}

#[derive(Clone, Debug)]
pub struct LogQuery {
    args: Vec<OsString>,
}

impl LogQuery {
    pub fn new<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    fn flag(&self, flag: &str) -> bool {
        self.args.iter().take_while(|a| *a != "--").any(|a| a == flag)
    }

    fn name_only(&self) -> bool {
        self.flag("--follow") && !self.flag("--patch")
    }

    fn inv(&self) -> Invocation {
        let mut argv: Vec<OsString> = ["log", "-z", log::FORMAT, "--decorate=full", "--use-mailmap"]
            .into_iter()
            .map(OsString::from)
            .collect();
        // A line log can rename a/x to b/y. Give that patch unambiguous prefixes.
        let line_log = self
            .args
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg.as_encoded_bytes().starts_with(b"-L"));
        if line_log {
            argv.extend(["--src-prefix=a/", "--dst-prefix=b/"].map(OsString::from));
        } else {
            argv.push("--no-prefix".into());
        }
        if self.name_only() {
            argv.push("--name-only".into());
        }
        argv.extend(self.args.iter().cloned());
        let inv = Invocation::read(argv);
        if line_log || self.flag("--patch") {
            inv.patch_format()
        } else {
            inv
        }
    }
}

impl ReadQuery for LogQuery {
    type Output = Vec<LogEntry>;

    fn invocation(&self) -> Invocation {
        self.inv()
    }

    fn parse(self, out: GitOutput) -> Result<Vec<LogEntry>, GitError> {
        LogParser::new(self.name_only()).parse(&out.complete_stdout("log")?)
    }
}

impl StreamQuery for LogQuery {
    type Batch = LogBatch;

    fn invocation(&self) -> Invocation {
        self.inv()
    }

    fn decoder(&self) -> Box<dyn StreamDecoder<LogBatch>> {
        Box::new(LogParser::new(self.name_only()))
    }
}

impl StreamDecoder<LogBatch> for LogParser {
    fn push(&mut self, chunk: &[u8]) -> Result<Option<LogBatch>, GitError> {
        Ok(non_empty(LogBatch(LogParser::push(self, chunk)?)))
    }

    fn finish(self: Box<Self>) -> Result<Option<LogBatch>, GitError> {
        LogParser::finish(*self).map(|last| last.map(|entry| LogBatch(vec![entry])))
    }
}

/// Paths after `--` are literal.
#[derive(Clone, Debug)]
pub struct DiffQuery {
    args: Vec<OsString>,
    pub(crate) stream_limit: Option<usize>,
    pub(crate) protected: HashSet<RepoPath>,
}

impl DiffQuery {
    pub fn no_index(args: &[OsString]) -> bool {
        args.first().is_some_and(|a| a == "diff")
            && args
                .iter()
                .skip(1)
                .take_while(|a| *a != "--")
                .any(|a| a == "--no-index")
    }

    /// A diff command; its first argument is the subcommand.
    pub fn new<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            args: args.into_iter().map(Into::into).collect(),
            stream_limit: None,
            protected: HashSet::new(),
        }
    }

    fn inv(&self) -> Invocation {
        let mut args = self.args.iter().cloned();
        let mut argv: Vec<OsString> = args.next().into_iter().collect();
        argv.extend(["--no-ext-diff", "--no-prefix"].map(OsString::from));
        argv.extend(args);
        Invocation::new(Classes::READ | Classes::READ_INDEX, argv).patch_format()
    }
}

impl ReadQuery for DiffQuery {
    type Output = DiffSet;

    fn invocation(&self) -> Invocation {
        self.inv()
    }

    fn parse(self, out: GitOutput) -> Result<DiffSet, GitError> {
        let command = self.args.first().and_then(|arg| arg.to_str()).unwrap_or("diff");
        let out = if self.accepts_exit(&out.exit, &out.stderr) {
            out
        } else {
            out.checked(command)?
        };
        let mut set = diff::parse(&out.stdout);
        set.protect(&self.protected);
        set.truncated = out.truncated;
        Ok(set)
    }
}

impl StreamQuery for DiffQuery {
    type Batch = DiffSet;

    fn invocation(&self) -> Invocation {
        self.inv()
    }

    fn decoder(&self) -> Box<dyn StreamDecoder<DiffSet>> {
        let mut splitter = DiffSplitter::with_limit(self.stream_limit);
        splitter.protected = self.protected.clone();
        Box::new(splitter)
    }

    fn accepts_exit(&self, exit: &ExitInfo, stderr: &[u8]) -> bool {
        // Git can also exit 1 when it cannot open a path.
        exit.success()
            || (exit.status == ExitStatus::Code(1)
                && Self::no_index(&self.args)
                && stderr
                    .split(|&b| b == b'\n')
                    .all(|line| line.is_empty() || line.starts_with(b"warning: ")))
    }
}

impl StreamDecoder<DiffSet> for DiffSplitter {
    fn push(&mut self, chunk: &[u8]) -> Result<Option<DiffSet>, GitError> {
        let before = self.limit_reached();
        let files = DiffSplitter::push(self, chunk)
            .into_iter()
            .map(diff::parse_file)
            .collect();
        let mut set = DiffSet {
            files,
            truncated: !before && self.limit_reached(),
        };
        set.protect(&self.protected);
        Ok(non_empty(set))
    }

    fn finish(mut self: Box<Self>) -> Result<Option<DiffSet>, GitError> {
        let protected = std::mem::take(&mut self.protected);
        let mut set = DiffSet {
            truncated: self.truncated(),
            files: DiffSplitter::finish(*self)
                .into_iter()
                .map(diff::parse_file)
                .collect(),
        };
        set.protect(&protected);
        Ok(non_empty(set))
    }
}

#[derive(Clone, Debug)]
pub struct BlameQuery {
    file: RepoPath,
    contents: Option<Bytes>,
    args: Vec<OsString>,
}

impl BlameQuery {
    pub fn new<I, S>(file: RepoPath, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            file,
            contents: None,
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// Include unsaved edits in the working copy.
    pub fn with_contents(mut self, contents: Bytes) -> Self {
        self.contents = Some(contents);
        self
    }
}

impl StreamQuery for BlameQuery {
    type Batch = BlameBatch;

    fn invocation(&self) -> Invocation {
        let mut argv: Vec<OsString> = ["blame", "--incremental"].map(OsString::from).into();
        argv.extend(self.args.iter().cloned());
        if self.contents.is_some() {
            argv.extend(["--contents".into(), "-".into()]);
        }
        argv.push("--".into());
        argv.push(self.file.to_os_string());
        Invocation::read(argv).input(self.contents.clone().map_or(Input::None, Input::Bytes))
    }

    fn decoder(&self) -> Box<dyn StreamDecoder<BlameBatch>> {
        Box::new(BlameParser::default())
    }
}

impl StreamDecoder<BlameBatch> for BlameParser {
    fn push(&mut self, chunk: &[u8]) -> Result<Option<BlameBatch>, GitError> {
        Ok(non_empty(BlameBatch(BlameParser::push(self, chunk)?)))
    }

    fn finish(self: Box<Self>) -> Result<Option<BlameBatch>, GitError> {
        BlameParser::finish(*self).map(|()| None)
    }
}

#[derive(Clone, Debug)]
pub struct RefsQuery {
    patterns: Vec<OsString>,
}

impl RefsQuery {
    pub fn new<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            patterns: patterns.into_iter().map(Into::into).collect(),
        }
    }
}

impl ReadQuery for RefsQuery {
    type Output = Vec<RefEntry>;

    fn invocation(&self) -> Invocation {
        let mut argv: Vec<OsString> = vec!["for-each-ref".into(), refs::FORMAT.into()];
        argv.extend(self.patterns.iter().cloned());
        Invocation::read(argv)
    }

    fn parse(self, out: GitOutput) -> Result<Vec<RefEntry>, GitError> {
        refs::parse(&out.checked("for-each-ref")?.stdout)
    }
}

fn non_empty<B: Merge>(batch: B) -> Option<B> {
    (batch.weight() > 0).then_some(batch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(inv: &Invocation) -> Vec<String> {
        inv.args()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn remote_operands_follow_the_network_options() {
        let fetch = NetworkOp::fetch(Some("-f"), &["--prune"]);
        let pull = NetworkOp::pull(Some("-f"), Some("refs/heads/topic"), &["--ff-only"]);
        assert_eq!(
            args(fetch.invocation()),
            ["fetch", "--progress", "--prune", "--", "-f"]
        );
        assert_eq!(
            args(pull.invocation()),
            ["pull", "--progress", "--ff-only", "--", "-f", "refs/heads/topic"]
        );
        assert_eq!(
            args(NetworkOp::ls_remote("-f").invocation()),
            ["ls-remote", "--", "-f"]
        );
    }

    #[test]
    fn push_options_end_before_a_remote_named_like_an_option() {
        let tag = "refs/tags/release";
        let push = NetworkOp::push("-f", &[], &["--tags"]);
        let explicit = NetworkOp::push("-f", &[tag], &["--"]);
        let delete = NetworkOp::delete_refs("-f", [tag]);
        let delete_at = NetworkOp::delete_ref_at("-f", "refs/heads/topic", "abc");
        assert_eq!(
            args(push.invocation()),
            ["push", "-v", "--progress", "--tags", "--", "-f"]
        );
        assert_eq!(
            args(explicit.invocation()),
            ["push", "-v", "--progress", "--", "-f", tag]
        );
        assert_eq!(
            args(delete.invocation()),
            ["push", "-v", "--progress", "--delete", "--", "-f", tag]
        );
        assert_eq!(
            args(delete_at.invocation()),
            [
                "push",
                "-v",
                "--progress",
                "--force-with-lease=refs/heads/topic:abc",
                "--delete",
                "--",
                "-f",
                "refs/heads/topic"
            ]
        );
    }

    #[test]
    fn the_editor_protocol_is_left_out_of_standard_error() {
        let consumed = |stderr: &'static [u8]| {
            let (kept, cancelled) = editor_lines(Bytes::from_static(stderr));
            (String::from_utf8(kept.to_vec()).expect("text"), cancelled)
        };
        assert_eq!(
            consumed(b"\nNED-EDITOR: OPEN .git/COMMIT_EDITMSG\n"),
            (String::new(), false),
            "with the line break before it"
        );
        assert_eq!(
            consumed(b"hook\n\nNED-EDITOR: OPEN COMMIT_EDITMSG\n[main 1a2b3c4] Fix\n"),
            ("hook\n[main 1a2b3c4] Fix\n".to_owned(), false)
        );
        assert_eq!(
            consumed(b"partial\nNED-EDITOR: OPEN COMMIT_EDITMSG\n"),
            ("partial\n".to_owned(), false),
            "the line break that ended a partial line stays"
        );
        assert_eq!(
            consumed(b"blank\n\n\nNED-EDITOR: OPEN COMMIT_EDITMSG\n"),
            ("blank\n\n".to_owned(), false),
            "a blank line before it stays"
        );
        let problem = b"\nNED-EDITOR: OPEN COMMIT_EDITMSG\n\nNED-EDITOR: CANCELLED\n\
            error: there was a problem with the editor 'ned-edit'\n";
        assert_eq!(
            consumed(problem),
            (
                "error: there was a problem with the editor 'ned-edit'\n".to_owned(),
                true
            ),
            "the editor said the user cancelled"
        );
        let plain = b"error: there was a problem with the editor 'false'\n";
        assert_eq!(
            consumed(plain),
            (String::from_utf8_lossy(plain).into_owned(), false),
            "git's words alone tell no cancel"
        );
    }
}
