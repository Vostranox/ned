// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git pickers and the repository switcher.
//! Stream file and line histories because `--follow` and `-L` can take seconds to finish.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::future::{OptionFuture, join};
use ned_base::{BufferId, CancelToken, FileLocation, PickerId, Prio, SubId, ViewId};
use ned_complete::preview::{Preview, TargetPreview};
use ned_complete::session::{
    Choice, EmptyInput, PickerContext, PickerDef, SessionSpec, SortOrder, define_picker, pick,
    starting_narrow,
};
use ned_complete::source::fixed::StaticSource;
use ned_complete::source::{
    Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest, deliver,
};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::Args;
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::list::index::{Target, Visit};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{TaskHandle, TaskScope};
use ned_core::view::history::by_recency;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::parse::log::StashEntry;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::repo::class::Classes;
use ned_git::repo::{StreamDecoder, StreamQuery};
use ned_git::{GitError, RepoHandle};
use ned_platform::fs::FileKind;
use ned_text::{HistoryPolicy, Text};
use tokio_util::bytes::Bytes;

use crate::AsyncRun;
use crate::branch::{self, split_remote_branch};
use crate::diff_buffer::{self, DiffSpec};
use crate::revision::{self, Rev};
use crate::sections;
use crate::stash;
use crate::status::{self, STATUS_MODE};

ned_core::declare_options! {
    /// Whether `git.switch_repo` offers the repositories whose status was shown.
    ///
    /// Narrowed with `h`; off by default, so none are recorded.
    pub SWITCH_REPO_HISTORY: bool = "git.switch_repo.history", default false, scopes GLOBAL, flags PERSIST;
    /// Whether `git.switch_repo` offers the repositories it knows of.
    ///
    /// Those under `git.repository_directories`, narrowed with `r`.
    pub SWITCH_REPO_KNOWN: bool = "git.switch_repo.known", default false, scopes GLOBAL, flags PERSIST;
    /// Where `git.switch_repo` looks for repositories: `DIR` or `DIR:DEPTH`.
    ///
    /// `DEPTH` says how deep below `DIR` repositories are looked for (0,
    /// the directory itself, by default).
    pub REPOSITORY_DIRECTORIES: Vec<Arc<str>> = "git.repository_directories", default Vec::new(),
        scopes GLOBAL, flags PERSIST;
}

const PREVIEW_KIND: &str = "preview";

const REPO_HISTORY: &str = "git-repository";

const REPO_HISTORY_MAX: usize = 50;

const SWITCH_HISTORY: &str = "git-switch-repo";

const PREVIEWS: usize = 20;

const PREVIEW_CACHE_BYTES: usize = 8 * 1024 * 1024;

const PREVIEW_LIMIT: usize = 1024 * 1024;

const PREVIEW_CUT: &str = "\n[The preview stops here: git's output passed 1 MiB]\n";

/// This prefix of [`COMMIT_FORMAT`] separates log records from both NUL-delimited names and patch bodies,
/// which can contain SOH bytes.
const LOG_START: &[u8] = b"\x01\0\0\0\x01";
const COMMIT_FORMAT: &str = "%x01%x00%x00%x00%x01%H%x00%h%x00%ad%x00%an%x00%D%x00%s";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Pick {
    Commit {
        oid: String,
        /// Paths as named at this commit.
        files: Vec<RepoPath>,
    },
    LineCommit {
        oid: String,
        /// The file at that commit.
        files: Vec<RepoPath>,
        patch: Arc<str>,
    },
    Changed {
        path: RepoPath,
        /// Its two status letters (`??`, ` M`, `D `).
        status: String,
        location: Option<FileLocation>,
    },
    Branch {
        name: String,
        refname: String,
        remote: bool,
    },
    Stash(StashEntry),
}

fn candidate(text: String, pick: Pick) -> Candidate {
    Candidate::new(text).with_target(Target::Custom(Arc::new(pick)))
}

pub(crate) fn pick_of(c: &Candidate) -> Option<&Pick> {
    match &c.target {
        Some(Target::Custom(payload)) => payload.downcast_ref::<Pick>(),
        _ => None,
    }
}

fn commit_text(hash: &str, date: &str, author: &str, refs: &str, subject: &str) -> String {
    let refs = if refs.is_empty() {
        String::new()
    } else {
        format!("({refs}) ")
    };
    format!("{hash}  {date}  {refs}{subject}  {author}")
}

fn log_records(mut output: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let data = output.strip_prefix(LOG_START)?;
        let end = data
            .windows(LOG_START.len())
            .position(|w| w == LOG_START)
            .unwrap_or(data.len());
        let (record, next) = data.split_at(end);
        output = next;
        Some(record)
    })
}

/// With `--follow`, `--name-only` supplies the path at each commit after the format fields.
pub(crate) fn parse_log(out: &[u8], file: Option<&RepoPath>) -> Vec<Candidate> {
    log_records(out)
        .filter_map(|record| {
            let mut fields = record.split(|&b| b == 0);
            let [id, hash, date, author, refs, subject] =
                [(); 6].map(|()| fields.next().map(String::from_utf8_lossy));
            let (id, hash, date, author, refs, subject) = (id?, hash?, date?, author?, refs?, subject?);
            let files = match file {
                Some(file) => {
                    let named = fields
                        .next()
                        .map(|f| f.strip_prefix(b"\n").unwrap_or(f))
                        .filter(|f| !f.is_empty());
                    vec![named.map_or_else(|| file.clone(), RepoPath::from_bytes)]
                }
                None => Vec::new(),
            };
            Some(
                candidate(
                    commit_text(&hash, &date, &author, &refs, &subject),
                    Pick::Commit {
                        oid: id.clone().into_owned(),
                        files,
                    },
                )
                .with_key(&*id),
            )
        })
        .collect()
}

/// `log_line` forces the `b/` prefix. A tab separates the path from any timestamp.
fn patch_file(patch: &[u8]) -> Option<RepoPath> {
    let name = patch
        .split(|&b| b == b'\n')
        .find_map(|line| line.strip_prefix(b"+++ "))?;
    let field = name.split(|&b| b == b'\t').next()?;
    let decoded = ned_git::parse::quoted_path::decode(field);
    Some(RepoPath::from_bytes(decoded.strip_prefix(b"b/")?))
}

pub(crate) fn parse_line_log(out: &[u8], file: &RepoPath) -> Vec<Candidate> {
    log_records(out)
        .filter_map(|entry| {
            let end = entry.iter().position(|&b| b == b'\n').unwrap_or(entry.len());
            let (head, patch) = entry.split_at(end);
            let head = String::from_utf8_lossy(head);
            let fields: Vec<_> = head.split('\0').collect();
            let [id, hash, date, author, refs, subject] = fields[..] else {
                return None;
            };
            let patch = patch.trim_ascii();
            let at_commit = patch_file(patch).unwrap_or_else(|| file.clone());
            Some(
                candidate(
                    commit_text(hash, date, author, refs, subject),
                    Pick::LineCommit {
                        oid: id.to_owned(),
                        files: vec![at_commit],
                        patch: Arc::from(String::from_utf8_lossy(patch).as_ref()),
                    },
                )
                .with_key(id),
            )
        })
        .collect()
}

/// In `status -z` a rename or copy lists its source after the destination.
pub(crate) fn parse_status(out: &[u8]) -> Vec<Candidate> {
    const FILE_START: u8 = 3;
    let mut entries = out.split(|&b| b == 0).filter(|e| !e.is_empty());
    let mut candidates = Vec::new();
    while let Some(entry) = entries.next() {
        let (Some(status), Some(path)) = (entry.get(..2), entry.get(usize::from(FILE_START)..)) else {
            continue;
        };
        let status = String::from_utf8_lossy(status);
        let path = RepoPath::from_bytes(path);
        if status.contains(['R', 'C']) {
            entries.next();
        }
        let mut row = candidate(
            format!("{status} {}", path.label()),
            Pick::Changed {
                path,
                status: status.into_owned(),
                location: None,
            },
        );
        row.prefix_len = FILE_START;
        candidates.push(row);
    }
    candidates
}

pub(crate) fn parse_branches(out: &str) -> Vec<Candidate> {
    out.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\0').collect();
            let [head, refname, date, subject] = fields[..] else {
                return None;
            };
            let remote = refname.starts_with("refs/remotes/");
            let name = refname
                .strip_prefix(if remote { "refs/remotes/" } else { "refs/heads/" })?
                .to_owned();
            if name.ends_with("/HEAD") {
                return None;
            }
            let mark = if head == "*" { "* " } else { "  " };
            Some(candidate(
                format!("{mark}{name}  {date}  {subject}"),
                Pick::Branch {
                    name,
                    refname: refname.to_owned(),
                    remote,
                },
            ))
        })
        .collect()
}

pub(crate) fn parse_stashes(out: &str) -> Vec<Candidate> {
    out.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\0').collect();
            let [name, date, subject, oid] = fields[..] else {
                return None;
            };
            Some(candidate(
                format!("{name}  {date}  {subject}"),
                Pick::Stash(StashEntry {
                    selector: name.to_owned(),
                    oid: oid.to_owned(),
                    message: subject.to_owned(),
                    ..Default::default()
                }),
            ))
        })
        .collect()
}

pub(crate) fn parse_people(out: &str) -> Vec<Candidate> {
    out.lines()
        .filter_map(|line| {
            let (count, person) = line.trim_start().split_once('\t')?;
            let counted = !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit());
            counted.then(|| Candidate::new(person))
        })
        .collect()
}

type Parse = Arc<dyn Fn(&[u8]) -> Vec<Candidate> + Send + Sync>;

struct PickerQuery {
    boundary: fn(&[u8]) -> usize,
    args: Vec<OsString>,
    parse: Parse,
}

impl StreamQuery for PickerQuery {
    type Batch = CandidateBatch;

    fn invocation(&self) -> GitInvocation {
        GitInvocation::read(self.args.clone())
    }

    fn decoder(&self) -> Box<dyn StreamDecoder<CandidateBatch>> {
        Box::new(RecordDecoder {
            boundary: self.boundary,
            parse: Arc::clone(&self.parse),
            pending: Vec::new(),
        })
    }
}

/// The complete records end where the last record starts.
pub(crate) fn complete_records(out: &[u8]) -> usize {
    out.windows(LOG_START.len())
        .rposition(|w| w == LOG_START)
        .unwrap_or(0)
}

/// A rename or copy is complete only after both NUL-terminated paths.
fn complete_status(bytes: &[u8]) -> usize {
    let mut consumed = 0;
    let mut rest = bytes;
    while let Some(end) = rest.iter().position(|b| *b == 0) {
        let pair = rest
            .get(..2)
            .is_some_and(|xy| xy.iter().any(|b| matches!(b, b'R' | b'C')));
        let mut n = end + 1;
        if pair {
            let Some(second) = rest[n..].iter().position(|b| *b == 0) else {
                break;
            };
            n += second + 1;
        }
        consumed += n;
        rest = &rest[n..];
    }
    consumed
}

struct RecordDecoder {
    boundary: fn(&[u8]) -> usize,
    parse: Parse,
    pending: Vec<u8>,
}

impl RecordDecoder {
    fn batch(&self, records: &[u8]) -> Option<CandidateBatch> {
        let candidates = (self.parse)(records);
        (!candidates.is_empty()).then_some(CandidateBatch(candidates))
    }
}

impl StreamDecoder<CandidateBatch> for RecordDecoder {
    fn push(&mut self, chunk: &[u8]) -> Result<Option<CandidateBatch>, GitError> {
        self.pending.extend_from_slice(chunk);
        let complete = (self.boundary)(&self.pending);
        if complete == 0 {
            return Ok(None);
        }
        let rest = self.pending.split_off(complete);
        let records = std::mem::replace(&mut self.pending, rest);
        Ok(self.batch(&records))
    }

    fn finish(self: Box<Self>) -> Result<Option<CandidateBatch>, GitError> {
        Ok(self.batch(&self.pending))
    }
}

/// Wait briefly for the preferred row so it can appear first, then stream the listing in parallel.
const COMMIT_ROW_WAIT: Duration = Duration::from_millis(200);

#[derive(Clone)]
enum Preferred {
    Row(Box<Candidate>),
    Commit(Arc<str>),
}

type PreferredKey = Arc<OnceLock<Arc<str>>>;

/// A commit can gain a tag between the search and the listing. Only unkeyed rows use their text.
fn row_key(row: &Candidate) -> &Arc<str> {
    row.key.as_ref().unwrap_or(&row.text)
}

struct PickerSource {
    boundary: fn(&[u8]) -> usize,
    preferred: Option<Preferred>,
    category: &'static str,
    repo: RepoHandle,
    args: Vec<OsString>,
    parse: Parse,
}

impl Source for PickerSource {
    fn streams_rows(&self) -> bool {
        true
    }

    fn has_stable_keys(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        self.category
    }

    fn category(&self) -> Category {
        Category::Custom(Arc::from(self.category))
    }

    fn reading(&self) -> Option<&'static str> {
        Some("Reading Git…")
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let preferred_key = PreferredKey::default();
        let query = PickerQuery {
            boundary: self.boundary,
            args: self.args.clone(),
            parse: {
                let (parse, preferred) = (Arc::clone(&self.parse), Arc::clone(&preferred_key));
                Arc::new(move |out| {
                    let mut rows = parse(out);
                    if let Some(key) = preferred.get() {
                        rows.retain(|row| row_key(row) != key);
                    }
                    rows
                })
            },
        };
        let search = CommitSearch {
            repo: self.repo.clone(),
            args: self.args.clone(),
            parse: Arc::clone(&self.parse),
            preferred: Arc::clone(&preferred_key),
            cancel: req.cancel.clone(),
        };
        let preferred = self.preferred.clone();
        cx.spawn(TaskScope::Detached, "git-picker", move |core| {
            Box::pin(async move {
                let repo = search.repo.clone();
                let mut searching = None;
                match preferred {
                    Some(Preferred::Row(row)) => {
                        preferred_key.get_or_init(|| Arc::clone(row_key(&row)));
                        if sink.push(CandidateBatch(vec![*row])).await.is_err() {
                            return;
                        }
                    }
                    Some(Preferred::Commit(commit)) => {
                        let mut found = Box::pin(search.run(core.clone(), commit, sink.clone()));
                        if tokio::time::timeout(COMMIT_ROW_WAIT, &mut found).await.is_err() {
                            searching = Some(found);
                        }
                    }
                    None => {}
                }
                let stream = repo.stream(query, sink.clone(), req.cancel.clone());
                let listing = async {
                    match stream.finished().await {
                        Ok(()) | Err(GitError::Cancelled) => {}
                        Err(err) => ned_complete::session::report(
                            &core.services().core,
                            &req.cancel,
                            ned_complete::session::SearchReport::Failed(err.to_string()),
                        ),
                    }
                };
                let ((), found) = join(listing, OptionFuture::from(searching)).await;
                // The listing may have handed over its own row of the commit just after the search did.
                if let Some(row) = found.flatten() {
                    let _ = sink.push(CandidateBatch(vec![row])).await;
                }
            })
        });
        Ok(())
    }
}

struct CommitSearch {
    repo: RepoHandle,
    args: Vec<OsString>,
    parse: Parse,
    preferred: PreferredKey,
    cancel: CancelToken,
}

impl CommitSearch {
    /// Prefer the search result even for the same commit. A line history starting at the tip
    /// can show a patch for a different line.
    async fn run(self, core: AsyncCx, commit: Arc<str>, sink: CandidateSink) -> Option<Candidate> {
        let row = self.row(&commit).await?;
        self.preferred.get_or_init(|| Arc::clone(row_key(&row)));
        sink.push(CandidateBatch(vec![row.clone()])).await.ok()?;
        let default = Arc::clone(&row.text);
        ned_complete::session::set_default(&core.services().core, &self.cancel, default);
        Some(row)
    }

    /// A path-limited log can return an ancestor instead of the requested commit.
    async fn row(&self, commit: &str) -> Option<Candidate> {
        let id = sections::commit_hash(&self.repo, commit, false, &self.cancel)
            .await
            .ok()?;
        let mut args = self.args.clone();
        let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
        args.splice(end..end, ["--max-count=1".into(), id.as_str().into()]);
        let output = self
            .repo
            .run(GitInvocation::read(args), self.cancel.clone())
            .await
            .and_then(|out| out.complete_stdout("log"))
            .ok()?;
        (self.parse)(&output)
            .into_iter()
            .find(|row| row.key.as_deref() == Some(id.as_str()))
    }
}

async fn listed(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    args: &[&str],
    parse: Parse,
) -> Result<Vec<Candidate>, CmdError> {
    let command = args.first().copied().unwrap_or("git");
    let out = repo
        .run(GitInvocation::read(args.iter().copied()), inv.cancel.clone())
        .await
        .and_then(|out| out.checked(command))
        .map_err(sections::git_error)?;
    let cpu = core.services().cpu.clone();
    let candidates = cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |_| parse(&out.stdout))
        .await
        .map_err(|_| CmdError::Cancelled)?;
    if candidates.is_empty() {
        return Err(CmdError::user("Nothing to pick"));
    }
    Ok(candidates)
}

pub const PEOPLE: &str = "git-people";

#[derive(Default)]
struct PreviewState {
    /// Preview texts by key, the newest last.
    cache: VecDeque<(String, Text)>,
    bytes: usize,
    task: Option<(TaskHandle, CancelToken)>,
    buffer: Option<BufferId>,
}

impl PreviewState {
    fn stop_read(&mut self) {
        if let Some((task, stop)) = self.task.take() {
            task.cancel();
            stop.cancel();
        }
    }

    fn select(&mut self, pick: Option<&Pick>) -> Option<Text> {
        self.stop_read();
        match pick? {
            Pick::LineCommit { patch, .. } => Some(Text::from(&**patch)),
            pick => self.hit(&preview_key(pick)),
        }
    }

    fn hit(&mut self, key: &str) -> Option<Text> {
        let at = self.cache.iter().position(|(k, _)| k == key)?;
        let entry = self.cache.remove(at)?;
        let text = entry.1.clone();
        self.cache.push_back(entry);
        Some(text)
    }

    fn insert(&mut self, key: String, text: Text) {
        if let Some(at) = self.cache.iter().position(|(k, _)| *k == key)
            && let Some((_, old)) = self.cache.remove(at)
        {
            self.bytes -= old.len();
        }
        self.bytes += text.len();
        self.cache.push_back((key, text));
        while self.cache.len() > PREVIEWS || (self.bytes > PREVIEW_CACHE_BYTES && self.cache.len() > 1) {
            if let Some((_, old)) = self.cache.pop_front() {
                self.bytes -= old.len();
            }
        }
    }
}

struct GitPreview {
    repo: RepoHandle,
    state: Rc<RefCell<PreviewState>>,
}

fn preview_key(pick: &Pick) -> String {
    match pick {
        Pick::Commit { oid, files } | Pick::LineCommit { oid, files, .. } => {
            format!(
                "show {oid} {}",
                files.iter().map(RepoPath::label).collect::<Vec<_>>().join(" ")
            )
        }
        Pick::Changed { path, status, .. } if status == "??" => format!("diff ?? {}", path.label()),
        Pick::Changed { path, .. } => format!("diff {}", path.label()),
        Pick::Branch { refname, .. } => format!("branch {refname}"),
        Pick::Stash(entry) => format!("stash {}", entry.oid),
    }
}

fn needs_base(pick: &Pick) -> bool {
    matches!(pick, Pick::Changed { status, .. } if status != "??")
}

fn preview_args(pick: &Pick, base: &str) -> Vec<OsString> {
    let words = |w: &[&str]| w.iter().map(OsString::from).collect::<Vec<_>>();
    match pick {
        Pick::Commit { oid, files } | Pick::LineCommit { oid, files, .. } => {
            let mut args = words(&["show", "--no-color", "--stat", "--patch", oid]);
            if !files.is_empty() {
                args.push("--".into());
                args.extend(files.iter().map(RepoPath::to_os_string));
            }
            args
        }
        Pick::Changed { path, status, .. } => {
            let mut args = if status == "??" {
                words(&[
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-index",
                    "--",
                    "/dev/null",
                ])
            } else {
                words(&["diff", "--no-color", "--no-ext-diff", base, "--"])
            };
            args.push(path.to_os_string());
            args
        }
        Pick::Branch { refname, .. } => {
            let format = format!("--format={COMMIT_FORMAT}");
            words(&[
                "log",
                "--no-color",
                "--date=short",
                "--max-count=100",
                &format,
                refname,
                "--",
            ])
        }
        Pick::Stash(entry) => words(&["stash", "show", "--no-color", "--stat", "--patch", &entry.oid]),
    }
}

fn branch_log(out: &str) -> String {
    texts_of(&parse_log(out.as_bytes(), None)).join("\n")
}

fn texts_of(candidates: &[Candidate]) -> Vec<&str> {
    candidates.iter().map(|c| &*c.text).collect()
}

fn preview_text(out: &[u8], branch: bool, truncated: bool) -> Text {
    let decoded = String::from_utf8_lossy(out);
    let mut text = if branch {
        branch_log(&decoded)
    } else {
        decoded.into_owned()
    };
    if truncated {
        text.push_str(PREVIEW_CUT);
    }
    Text::from(text.as_str())
}

/// `git diff` exits with 1 for differences.
async fn output(
    repo: &RepoHandle,
    inv: GitInvocation,
    cancel: &CancelToken,
) -> Result<(Bytes, bool), CmdError> {
    let command = inv.command();
    let out = repo.run(inv, cancel.clone()).await.map_err(sections::git_error)?;
    match out.code() {
        Some(0 | 1) => Ok((out.stdout, out.truncated)),
        _ => Err(CmdError::user(format!(
            "git {command}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
    }
}

/// Bypass the cache for errors and working tree changes so revisiting them reads fresh data.
async fn read_preview(
    core: &AsyncCx,
    repo: &RepoHandle,
    pick: &Pick,
    stop: &CancelToken,
) -> Result<(Text, bool), CmdError> {
    let base = if needs_base(pick) && repo.snapshot().head.oid.is_none() {
        diff_base(repo, stop).await?
    } else {
        "HEAD".to_owned()
    };
    let args = preview_args(pick, &base);
    let inv = GitInvocation::read(args).limit(PREVIEW_LIMIT);
    let (out, truncated, keep) = match output(repo, inv, stop).await {
        Ok((out, truncated)) => (out, truncated, !matches!(pick, Pick::Changed { .. })),
        Err(CmdError::Cancelled) => return Err(CmdError::Cancelled),
        Err(err) => (Bytes::from(err.to_string()), false, false),
    };
    let branch = matches!(pick, Pick::Branch { .. }) && keep;
    let cpu = core.services().cpu.clone();
    let text = cpu
        .run(Prio::Interactive, stop.clone(), move |_| {
            preview_text(&out, branch, truncated)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?;
    Ok((text, keep))
}

impl Preview for GitPreview {
    fn quick(&self, candidate: &Candidate) -> bool {
        match pick_of(candidate) {
            Some(Pick::LineCommit { .. }) => true,
            Some(pick) => {
                let key = preview_key(pick);
                self.state.borrow().cache.iter().any(|(k, _)| *k == key)
            }
            None => true,
        }
    }

    fn show(&self, cx: &mut Cx<'_>, session: PickerId, candidate: &Candidate) -> Result<(), CmdError> {
        let pick = pick_of(candidate);
        let ready = self.state.borrow_mut().select(pick);
        if let Some(text) = ready {
            return display(cx, &self.state, session, &self.repo.paths().worktree, text);
        }
        let Some(pick) = pick else {
            return TargetPreview.show(cx, session, candidate);
        };
        let key = preview_key(pick);
        let shared = Rc::clone(&self.state);
        let repo = self.repo.clone();
        let pick = pick.clone();
        let stop = CancelToken::detached();
        let process = stop.clone();
        let task = cx.spawn(TaskScope::Detached, "git-preview", move |core| {
            Box::pin(async move {
                let Ok((text, keep)) = read_preview(&core, &repo, &pick, &process).await else {
                    return;
                };
                let shown = core.update(|cx| {
                    if keep {
                        shared.borrow_mut().insert(key.clone(), text.clone());
                    }
                    let selected =
                        ned_complete::session::selected_candidate(cx.editor(), session).and_then(pick_of);
                    if selected.is_some_and(|pick| preview_key(pick) == key) {
                        display(cx, &shared, session, &repo.paths().worktree, text)
                    } else {
                        Ok(())
                    }
                });
                // The picker may have moved on or closed.
                drop(shown);
            })
        });
        self.state.borrow_mut().task = Some((task, stop));
        Ok(())
    }

    fn clear(&self, cx: &mut Cx<'_>, session: PickerId) {
        let buffer = {
            let mut state = self.state.borrow_mut();
            state.stop_read();
            state.buffer.take()
        };
        TargetPreview.clear(cx, session);
        if let Some(b) = buffer {
            cx.editor().kill_buffer(b);
        }
    }
}

/// Use diff highlighting without running hooks or starting language servers.
fn preview_buffer(cx: &mut Cx<'_>, name: &str, dir: &Path, text: Text) -> BufferId {
    let ed = cx.editor();
    let spec = BufferSpec {
        history: HistoryPolicy::None,
        ..BufferSpec::new(name, BufferKind::Special)
            .internal(PREVIEW_KIND)
            .in_dir(dir.to_path_buf())
            .with_text(text)
            .with_flags(BufferFlags::READ_ONLY)
    };
    let b = ed.create_buffer(spec);
    let mode = ed
        .buffers
        .get(b)
        .map(|buffer| buffer.text().clone())
        .and_then(|text| ned_core::mode::detect::detect(ed, Some(Path::new("preview.diff")), &text));
    if let Some(mode) = mode {
        // The preview is still usable as plain text if highlighting fails.
        drop(ned_core::mode::activate::set_major_for_display(cx, b, mode));
    }
    b
}

fn display(
    cx: &mut Cx<'_>,
    state: &Rc<RefCell<PreviewState>>,
    session: PickerId,
    dir: &Path,
    text: Text,
) -> CmdResult {
    let b = preview_buffer(cx, "git preview", dir, text);
    let shown = Candidate::new("preview").with_target(Target::Buffer(b));
    TargetPreview.show(cx, session, &shown)?;
    let previous = state.borrow_mut().buffer.replace(b);
    if let Some(previous) = previous.filter(|p| *p != b) {
        cx.editor().kill_buffer(previous);
    }
    Ok(())
}

/// Before the first commit, compute the empty tree ID in the repository's object format.
async fn diff_base(repo: &RepoHandle, stop: &CancelToken) -> Result<String, CmdError> {
    let head = GitInvocation::read(["rev-parse", "--verify", "--quiet", "HEAD"]);
    let out = repo.run(head, stop.clone()).await.map_err(sections::git_error)?;
    if out.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned());
    }
    diff_buffer::empty_tree(repo, stop).await
}

async fn pick_git(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: String,
    source: Rc<dyn Source>,
    default: Option<Arc<str>>,
) -> Result<Pick, CmdError> {
    let preview = GitPreview {
        repo: repo.clone(),
        state: Rc::default(),
    };
    let spec = SessionSpec {
        require_match: true,
        sort: SortOrder::Store,
        dir: Some(repo.paths().worktree.clone()),
        file_locations: source.name() == "git-status",
        default,
        preview: Some(Rc::new(preview)),
        ..SessionSpec::new(prompt, source)
    };
    match pick(core, Asker::of(inv), spec).await? {
        Choice::Candidate(c) => {
            let mut pick = pick_of(&c)
                .cloned()
                .ok_or_else(|| CmdError::user("Nothing to pick"))?;
            if let Pick::Changed { location, .. } = &mut pick {
                *location = c.location;
            }
            Ok(pick)
        }
        Choice::Input(_) => Err(CmdError::user("Nothing to pick")),
    }
}

async fn pick_listed(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
    category: &str,
    args: &[&str],
    parse: Parse,
) -> Result<Pick, CmdError> {
    let point = crate::point::AtPoint::read(core, inv)?;
    let file = point.relative_file(&repo.paths().worktree);
    let candidates = listed(core, inv, repo, args, parse).await?;
    let stash = point.stash.as_ref().and_then(|shown| {
        let entries = candidates.iter().filter_map(|c| match pick_of(c)? {
            Pick::Stash(entry) => Some(entry),
            _ => None,
        });
        stash::listed(entries, shown)
    });
    let default = candidates
        .iter()
        .find(|c| match pick_of(c) {
            Some(Pick::Changed { path, .. }) => file.as_ref() == Some(path),
            Some(Pick::Branch { refname, .. }) => point.full_ref().as_deref() == Some(refname),
            Some(Pick::Stash(entry)) => stash == Some(entry),
            _ => false,
        })
        .map(|c| Arc::clone(&c.text));
    let source = StaticSource::new(category, Category::Custom(Arc::from(category)), candidates);
    pick_git(core, inv, repo, prompt.to_owned(), Rc::new(source), default).await
}

enum LogPicker {
    Commits,
    Lines { start: String },
}

async fn pick_log(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: String,
    picker: LogPicker,
    mut args: Vec<OsString>,
    parse: Parse,
) -> Result<Pick, CmdError> {
    let (category, preferred) = match picker {
        LogPicker::Commits => {
            let point = crate::point::AtPoint::read(core, inv)?;
            ("git-commit", point.commit.map(Preferred::Commit))
        }
        LogPicker::Lines { start } => {
            // The mapped line numbers belong to this commit alone.
            args.push(start.into());
            ("git-line-commit", None)
        }
    };
    let source = PickerSource {
        boundary: complete_records,
        preferred,
        category,
        repo: repo.clone(),
        args,
        parse,
    };
    pick_git(core, inv, repo, prompt, Rc::new(source), None).await
}

fn show_commit(core: &AsyncCx, repo: &RepoHandle, oid: &str, files: &[RepoPath]) -> CmdResult {
    let rev = Rev {
        rev: Arc::from(oid),
        files: files.into(),
    };
    core.update(|cx| revision::open_revision(cx, repo, rev, Visit::Other).map(drop))?
}

/// The default path may be historical or still missing from the streamed listing.
pub(crate) async fn read_tracked_file(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
) -> Result<RepoPath, CmdError> {
    let default = crate::point::AtPoint::read(core, inv)?.relative_file(&repo.paths().worktree);
    let spec = tracked_files(repo.clone(), prompt, default.clone());
    match pick(core, Asker::of(inv), spec).await? {
        Choice::Candidate(c) => candidate_path(&c),
        Choice::Input(text) if !text.is_empty() => Ok(RepoPath::from(text.as_ref())),
        Choice::Input(_) => default.ok_or_else(|| CmdError::user("No file given")),
    }
}

pub(crate) fn file_rows(rows: &[Vec<u8>], default: Option<&RepoPath>) -> Vec<Candidate> {
    rows.iter()
        .map(|row| RepoPath::from_bytes(row))
        .filter(|f| Some(f) != default)
        .map(file_candidate)
        .collect()
}

pub(crate) fn file_candidate(path: RepoPath) -> Candidate {
    Candidate::new(path.label().as_ref()).with_target(Target::Custom(Arc::new(path)))
}

fn candidate_path(c: &Candidate) -> Result<RepoPath, CmdError> {
    if let Some(Target::Custom(path)) = &c.target
        && let Some(path) = path.downcast_ref::<RepoPath>()
    {
        return Ok(path.clone());
    }
    Err(CmdError::user("No file selected"))
}

/// Keep the original Git path with each label. Paths can contain non-UTF-8 bytes.
pub(crate) async fn choose_file(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    files: Vec<RepoPath>,
    visited: Option<&RepoPath>,
) -> Result<RepoPath, CmdError> {
    choose_file_at(core, inv, prompt, files, visited, None)
        .await
        .map(|(path, _)| path)
}

/// Only visits accept location suffixes. A literal filename takes precedence.
pub(crate) async fn choose_file_at(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    files: Vec<RepoPath>,
    visited: Option<&RepoPath>,
    worktree: Option<&Path>,
) -> Result<(RepoPath, Option<FileLocation>), CmdError> {
    let default = visited.filter(|v| files.contains(v)).cloned();
    let names = files.into_iter().map(file_candidate).collect();
    let source = Rc::new(StaticSource::new("git-files", Category::File, names));
    let label = match &default {
        Some(default) => format!("{prompt} (default {}): ", default.label()),
        None => format!("{prompt}: "),
    };
    let spec = SessionSpec {
        require_match: true,
        file_locations: worktree.is_some(),
        dir: worktree.map(Path::to_path_buf),
        default: default.as_ref().map(|p| Arc::from(p.label())),
        ..SessionSpec::new(label, source)
    };
    match pick(core, Asker::of(inv), spec).await? {
        Choice::Candidate(c) => Ok((candidate_path(&c)?, c.location)),
        Choice::Input(text) if text.is_empty() => default
            .map(|path| (path, None))
            .ok_or_else(|| CmdError::user("Nothing selected")),
        Choice::Input(_) if worktree.is_some() => Err(CmdError::user("Select a file of this revision")),
        Choice::Input(text) => Ok((RepoPath::from(text.as_ref()), None)),
    }
}

fn tracked_files(repo: RepoHandle, prompt: &str, default: Option<RepoPath>) -> SessionSpec {
    let selected: Option<Arc<str>> = default.as_ref().map(|f| Arc::from(f.label()));
    let label = selected
        .as_ref()
        .map_or_else(|| format!("{prompt}: "), |f| format!("{prompt} (default {f}): "));
    let source = TrackedFiles { repo, default };
    SessionSpec {
        default: selected,
        ..SessionSpec::new(label, Rc::new(source))
    }
}

fn build_tracked_files(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let point = crate::point::AtPoint::in_view(cx.editor(), ctx.buffer, ctx.view);
    let repo =
        sections::repo_of(cx.editor(), ctx.buffer).ok_or_else(|| CmdError::user("No Git repository"))?;
    let default = point.relative_file(&repo.paths().worktree);
    Ok(tracked_files(repo, "Files", default))
}

struct TrackedFiles {
    repo: RepoHandle,
    default: Option<RepoPath>,
}

impl Source for TrackedFiles {
    fn streams_rows(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "git-tracked-files"
    }
    fn category(&self) -> Category {
        Category::File
    }
    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let default = self.default.clone();
        let repo = self.repo.clone();
        cx.spawn(TaskScope::Detached, "git ls-files", move |core| {
            Box::pin(async move {
                if let Some(path) = &default
                    && sink
                        .push(CandidateBatch(vec![file_candidate(path.clone())]))
                        .await
                        .is_err()
                {
                    return;
                }
                let _activity = req.picker.and_then(|_| {
                    ned_core::redisplay::modeline::RunningActivity::begin(
                        &core,
                        "git ls-files",
                        "Listing tracked files (git ls-files)".to_owned(),
                    )
                    .ok()
                });
                let listing = crate::listing::Listing::new(
                    &repo,
                    &["ls-files", "-z", "--cached", "--deduplicate", "--full-name"],
                    0,
                    req.cancel.clone(),
                );
                if let Err(err) = listing
                    .candidates(&core, &sink, &req.cancel, move |rows| {
                        file_rows(rows, default.as_ref())
                    })
                    .await
                    && !req.cancel.is_cancelled()
                {
                    if req.picker.is_some() {
                        let _ = core.update(|cx| cx.editor().report_error("git ls-files", &err));
                    } else {
                        req.failed(&core.services().core, err.to_string());
                    }
                }
                sink.close();
            })
        });
        Ok(())
    }
}

async fn tracked_file(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle) -> Result<RepoPath, CmdError> {
    let not_tracked = || CmdError::user("Buffer is not visiting a file tracked by Git");
    let path = crate::point::AtPoint::read(core, inv)?
        .relative_file(&repo.paths().worktree)
        .ok_or_else(not_tracked)?;
    let args = ["ls-files".into(), "-z".into(), "--".into(), path.to_os_string()];
    if crate::menus::read_git_bytes(repo, &args).await?.is_empty() {
        return Err(not_tracked());
    }
    Ok(path)
}

async fn toplevel(core: &AsyncCx, inv: &Invocation) -> Result<RepoHandle, CmdError> {
    core.read(|r| crate::process_buffer::require_idle(r.editor(), inv.buffer))??;
    status::here(core, inv)
        .await?
        .ok_or_else(|| CmdError::user("Not in a Git repository"))
}

async fn log(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = toplevel(&core, &inv).await?;
    let parse: Parse = Arc::new(|out| parse_log(out, None));
    let prompt = "Commits: ".to_owned();
    let pick = pick_log(
        &core,
        &inv,
        &repo,
        prompt,
        LogPicker::Commits,
        log_args(&[]),
        parse,
    )
    .await?;
    show_pick(&core, &repo, &pick)
}

fn log_args(extra: &[&str]) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["log", "--no-color", "--date=short", "-z"]
        .into_iter()
        .map(OsString::from)
        .collect();
    args.push(format!("--format={COMMIT_FORMAT}").into());
    args.extend(extra.iter().map(OsString::from));
    args
}

fn show_pick(core: &AsyncCx, repo: &RepoHandle, pick: &Pick) -> CmdResult {
    match pick {
        Pick::Commit { oid, files } | Pick::LineCommit { oid, files, .. } => {
            show_commit(core, repo, oid, files)
        }
        _ => Err(CmdError::user("Not a commit")),
    }
}

async fn log_file(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = toplevel(&core, &inv).await?;
    let file = if core.read(|r| sections::ui_buffer(r.editor(), inv.buffer).is_some())? {
        read_tracked_file(&core, &inv, &repo, "Log file").await?
    } else {
        tracked_file(&core, &inv, &repo).await?
    };
    let mut args = log_args(&["--name-only", "--follow", "--"]);
    args.push(file.to_os_string());
    let followed = file.clone();
    let parse: Parse = Arc::new(move |out| parse_log(out, Some(&followed)));
    let prompt = format!("Commits of {}: ", file.label());
    let pick = pick_log(&core, &inv, &repo, prompt, LogPicker::Commits, args, parse).await?;
    show_pick(&core, &repo, &pick)
}

async fn log_line(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = toplevel(&core, &inv).await?;
    let trace = crate::log::trace(&core, &inv, &repo).await?;
    let args = vec![
        "log".into(),
        "--no-color".into(),
        "--date=short".into(),
        "--src-prefix=a/".into(),
        "--dst-prefix=b/".into(),
        trace.range,
        format!("--format={COMMIT_FORMAT}").into(),
    ];
    let prompt = format!("Commits of {}:{}: ", trace.file.label(), trace.first);
    let traced = trace.file;
    let parse: Parse = Arc::new(move |out| parse_line_log(out, &traced));
    let pick = pick_log(
        &core,
        &inv,
        &repo,
        prompt,
        LogPicker::Lines { start: trace.oid },
        args,
        parse,
    )
    .await?;
    show_pick(&core, &repo, &pick)
}

async fn status_pick(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = toplevel(&core, &inv).await?;
    let args = ["status", "--porcelain=v1", "-z", "--untracked-files=all"];
    let file = crate::point::AtPoint::read(&core, &inv)?.relative_file(&repo.paths().worktree);
    let preferred = if let Some(file) = file {
        let mut one: Vec<OsString> = args.into_iter().map(Into::into).collect();
        one.insert(0, "--literal-pathspecs".into());
        one.extend(["--".into(), file.to_os_string()]);
        let output = repo
            .run(GitInvocation::read(one), inv.cancel.clone())
            .await
            .and_then(|out| out.checked("status"))
            .map_err(sections::git_error)?;
        parse_status(&output.stdout)
            .into_iter()
            .find(|c| matches!(pick_of(c), Some(Pick::Changed { path, .. }) if path == &file))
    } else {
        None
    };
    let default = preferred.as_ref().map(|c| Arc::from(c.completion_text()));
    let source = PickerSource {
        preferred: preferred.map(|row| Preferred::Row(Box::new(row))),
        category: "git-status",
        repo: repo.clone(),
        args: args.into_iter().map(Into::into).collect(),
        parse: Arc::new(parse_status),
        boundary: complete_status,
    };
    let pick = pick_git(
        &core,
        &inv,
        &repo,
        "Changed files: ".into(),
        Rc::new(source),
        default,
    )
    .await?;
    let Pick::Changed { path, location, .. } = pick else {
        return Err(CmdError::user("Not a file"));
    };
    let absolute = path.under(&repo.paths().worktree);
    let vfs = Arc::clone(&core.services().vfs);
    if vfs.stat(&absolute).await.is_ok() {
        ned_core::files::visit::find_at(&core, inv.view, &absolute, location, &inv.cancel).await?;
        return Ok(());
    }
    let query = diff_buffer::range_query("HEAD").with_files(&[path.to_os_string()]);
    core.update(|cx| diff_buffer::open_diff(cx, &repo, DiffSpec::Query(query)).map(drop))?
}

async fn branches_pick(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = toplevel(&core, &inv).await?;
    let args = [
        "for-each-ref",
        "--sort=-committerdate",
        "--format=%(HEAD)%00%(refname)%00%(committerdate:relative)%00%(subject)",
        "refs/heads",
        "refs/remotes",
    ];
    let parse: Parse = Arc::new(|out| parse_branches(&String::from_utf8_lossy(out)));
    let pick = pick_listed(&core, &inv, &repo, "Branches: ", "git-branch", &args, parse).await?;
    let Pick::Branch {
        name,
        refname,
        remote,
    } = pick
    else {
        return Err(CmdError::user("Not a branch"));
    };
    let checkout = Classes::INDEX | Classes::WORKTREE | Classes::REFS;
    if !remote {
        return branch::switch(&core, &repo, checkout, &[&name, "--"])
            .await
            .map(drop);
    }
    let config = crate::menus::read_config(&repo).await?;
    let local = split_remote_branch(&name, config.remotes())
        .map(|(_, branch)| branch.to_owned())
        .ok_or_else(|| CmdError::user(format!("No configured remote for {name}")))?;
    let upstream = branch::local_upstream(&repo, &local).await?;
    if branch::check_upstream(&local, &name, upstream.as_deref())? {
        return branch::switch(&core, &repo, checkout, &[&local, "--"])
            .await
            .map(drop);
    }
    branch::switch(&core, &repo, checkout, &["--track", "-c", &local, &refname, "--"])
        .await
        .map(drop)
}

async fn stash_pick(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = toplevel(&core, &inv).await?;
    let args = ["stash", "list", "--format=%gd%x00%cr%x00%gs%x00%H"];
    let parse: Parse = Arc::new(|out| parse_stashes(&String::from_utf8_lossy(out)));
    let pick = pick_listed(&core, &inv, &repo, "Stashes: ", "git-stash", &args, parse).await?;
    let Pick::Stash(entry) = pick else {
        return Err(CmdError::user("Not a stash"));
    };
    stash::open_stash(&core, &repo, &entry).await
}

struct Repositories {
    rows: Vec<Candidate>,
    category: Category,
    keys: Vec<(char, Arc<str>)>,
}

impl Source for Repositories {
    fn name(&self) -> &str {
        "git-repositories"
    }

    fn category(&self) -> Category {
        self.category.clone()
    }

    fn narrowing(&self) -> Vec<(char, Arc<str>)> {
        self.keys.clone()
    }

    fn start(&self, cx: &mut Cx<'_>, _: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let key = starting_narrow(cx.editor());
        let rows = self
            .rows
            .iter()
            .filter(|row| key.is_none() || row.narrow == key)
            .cloned()
            .collect();
        deliver(cx, sink, CandidateBatch(rows));
        Ok(())
    }
}

fn status_buffers(ed: &Editor, origin: ViewId) -> Vec<(BufferId, PathBuf)> {
    let Some(status_mode) = ned_core::mode::named(ed, STATUS_MODE) else {
        return Vec::new();
    };
    by_recency(ed, origin)
        .into_iter()
        .filter(|&b| {
            ed.buffers.get(b).is_some_and(|buffer| {
                ned_core::mode::def::derived_p(&ed.reg.modes, buffer.major, status_mode)
            })
        })
        .filter_map(|b| {
            let repo = sections::repo_of(ed, b)?;
            Some((b, repo.paths().worktree.clone()))
        })
        .collect()
}

fn dir_candidate(dir: &Path, group: &str) -> Candidate {
    Candidate::new(ned_core::files::visit::abbreviate_dir(dir))
        .with_group(group)
        .with_target(Target::Dir(dir.to_path_buf()))
}

/// The journal keeps only one entry per directory. Retain buffer identities in this
/// session so a closed repository can fall between visits to status and staging.
#[derive(Default)]
struct StatusVisits(VecDeque<(BufferId, PathBuf)>);

impl StatusVisits {
    fn record(&mut self, id: BufferId, dir: &Path) {
        self.0.retain(|(buffer, _)| *buffer != id);
        self.0.push_front((id, dir.to_path_buf()));
        self.0.truncate(ned_core::view::history::HISTORY_LIMIT);
    }

    /// Insert closed repositories before the next older open buffer, without reordering
    /// the live buffers. The journal supplies the tail from earlier sessions.
    fn merge(&self, rows: &mut [(bool, Candidate)]) {
        let open: HashMap<_, _> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, (_, row))| {
                let Some(Target::Buffer(id)) = row.target else {
                    return None;
                };
                Some((id, i))
            })
            .collect();
        let mut next = open.len();
        let mut before = HashMap::new();
        for (id, dir) in self.0.iter().rev() {
            if let Some(&index) = open.get(id) {
                next = index;
            } else {
                before.insert(dir, next);
            }
        }
        rows.sort_by_key(|(_, row)| match &row.target {
            Some(Target::Buffer(id)) => (open[id], true),
            Some(Target::Dir(dir)) => (before.get(dir).copied().unwrap_or(open.len()), false),
            _ => (open.len(), true),
        });
    }
}

fn history_dirs(cx: &Cx<'_>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in ned_core::prompt::history::entries(cx, REPO_HISTORY) {
        let dir = PathBuf::from(&*entry);
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
        if dirs.len() == REPO_HISTORY_MAX {
            break;
        }
    }
    dirs
}

/// Only a numeric `:DEPTH` suffix counts, so a drive letter keeps its colon.
pub(crate) fn directory_entry(entry: &str, home: Option<&Path>) -> (PathBuf, usize) {
    let (dir, depth) = match entry.rsplit_once(':') {
        Some((dir, depth)) if depth.chars().all(|c| c.is_ascii_digit()) && !depth.is_empty() => {
            (dir, depth.parse().unwrap_or(0))
        }
        _ => (entry, 0),
    };
    let dir =
        ned_platform::path::expand_tilde_in(dir.as_ref(), home, ned_platform::path::Style::HOST).into_owned();
    (dir, depth)
}

async fn known_repositories(core: &AsyncCx, entries: Vec<(PathBuf, usize)>) -> Vec<PathBuf> {
    let vfs = Arc::clone(&core.services().vfs);
    let mut found = Vec::new();
    let mut pending = entries;
    while let Some((dir, depth)) = pending.pop() {
        if vfs.stat(&dir.join(".git")).await.is_ok() {
            found.push(dir);
            continue;
        }
        if depth == 0 {
            continue;
        }
        if let Ok(children) = vfs.list_dir(&dir).await {
            pending.extend(
                children
                    .into_iter()
                    .filter(|c| c.stat.kind == FileKind::Dir && !c.name.to_string_lossy().starts_with('.'))
                    .map(|c| (dir.join(&c.name), depth - 1)),
            );
        }
    }
    found.sort();
    found
}

async fn switch_repo(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (buffers, open, origin_dir, history_on, known_on, entries) = core.read(|r| {
        let ed = r.editor();
        let buffers = status_buffers(ed, inv.view);
        // A status outside this space is still open. Do not offer it again as a directory.
        let open: Vec<_> = buffers.iter().map(|(_, dir)| dir.clone()).collect();
        let held = ned_core::space::filter(ed, inv.frame);
        let origin_dir = inv.directory(ed);
        let buffers: Vec<_> = buffers
            .into_iter()
            .filter(|(id, _)| held.is_none_or(|set| set.contains(id)))
            .filter_map(|(id, dir)| {
                let row = Candidate::new(ed.buffers.get(id)?.name().clone())
                    .with_group("Open Repository")
                    .with_target(Target::Buffer(id));
                Some((row, dir))
            })
            .collect();
        let home = ned_platform::dirs::home();
        let opt_bool =
            |key: ned_core::option::Opt<bool>| ned_core::option::store::opt(ed, key, inv.buffer, inv.view);
        let entries: Vec<(PathBuf, usize)> =
            ned_core::option::store::opt(ed, REPOSITORY_DIRECTORIES, inv.buffer, inv.view)
                .iter()
                .map(|e| directory_entry(e, home.as_deref()))
                .collect();
        (
            buffers,
            open,
            origin_dir,
            opt_bool(SWITCH_REPO_HISTORY),
            opt_bool(SWITCH_REPO_KNOWN),
            entries,
        )
    })?;
    let history = if history_on {
        core.update(|cx| history_dirs(cx))?
    } else {
        Vec::new()
    };
    let known = if known_on {
        core.update(|cx| cx.gate().keep_until_prompt(inv.id))?;
        let _activity = ned_core::redisplay::modeline::RunningActivity::begin(
            &core,
            "git.switch_repo",
            "Finding known repositories".to_owned(),
        )?;
        ned_core::command::args::cancellable(&inv.cancel, known_repositories(&core, entries))
            .await?
            .into_iter()
            .filter(|d| !open.contains(d) && !history.contains(d))
            .collect()
    } else {
        Vec::new()
    };
    let current = origin_dir.as_ref().and_then(|dir| {
        open.iter()
            .chain(&history)
            .chain(&known)
            .filter(|root| dir.starts_with(root))
            .max_by_key(|root| root.components().count())
            .cloned()
    });
    let dirs =
        |paths: Vec<PathBuf>, name: &str| paths.into_iter().map(|d| (dir_candidate(&d, name), d)).collect();
    let closed: Vec<_> = history
        .iter()
        .filter(|dir| !open.contains(dir))
        .cloned()
        .collect();
    let origin_is_status = buffers
        .iter()
        .any(|(row, _)| matches!(row.target, Some(Target::Buffer(id)) if id == inv.buffer));
    let mut keys = Vec::new();
    let mut rows = Vec::new();
    let merge_history = !closed.is_empty();
    for (name, key, entries) in [
        ("Open Repository", 'b', buffers),
        ("Repository History", 'h', dirs(closed, "Repository History")),
        ("Known Repository", 'r', dirs(known, "Known Repository")),
    ] {
        if !entries.is_empty() {
            keys.push((key, Arc::from(name)));
        }
        for (mut row, dir) in entries {
            row.narrow = Some(key);
            let is_current = if origin_is_status {
                matches!(row.target, Some(Target::Buffer(id)) if id == inv.buffer)
            } else {
                Some(&dir) == current.as_ref()
            };
            rows.push((is_current, row));
        }
    }
    if merge_history {
        core.read(|r| {
            if let Some(visits) = r.editor().ext.get::<StatusVisits>() {
                visits.merge(&mut rows);
            }
        })?;
    }
    rows.sort_by_key(|(is_current, _)| *is_current);
    let rows: Vec<_> = rows.into_iter().map(|(_, row)| row).collect();
    let first = rows
        .first()
        .ok_or_else(|| CmdError::user("No open git buffers or repository history"))?;
    let category = if matches!(first.target, Some(Target::Buffer(_))) {
        Category::Buffer
    } else {
        Category::Repository
    };
    let source = Repositories { rows, category, keys };
    let spec = SessionSpec {
        require_match: true,
        sort: SortOrder::Store,
        empty_input: EmptyInput::First,
        history: Some(Arc::from(SWITCH_HISTORY)),
        ..SessionSpec::new("Switch to repository: ", Rc::new(source))
    };
    let Choice::Candidate(chosen) = pick(&core, Asker::of(&inv), spec).await? else {
        return Err(CmdError::user("No repository chosen"));
    };
    match chosen.target {
        Some(Target::Buffer(b)) => core.update(|cx| {
            let ed = cx.editor();
            if ed.buffers.get(b).is_none() {
                return Err(CmdError::user("The buffer was killed"));
            }
            if ed.views.get(inv.view).is_some_and(|v| v.buffer != b) {
                ned_core::view::history::record(ed, inv.view);
            }
            // Quitting the target buffer should restore the windows from before the switch.
            sections::save_window_configuration(ed, b);
            ed.show_buffer(inv.view, b);
            Ok(())
        })?,
        Some(Target::Dir(dir)) => {
            let vfs = Arc::clone(&core.services().vfs);
            if vfs.stat(&dir).await.is_err() {
                return Err(CmdError::user(format!(
                    "Repository directory no longer exists: {}",
                    dir.display()
                )));
            }
            let repo = sections::repo(&core, &dir).await?;
            status::open_status(core, repo, true).await.map(drop)
        }
        _ => Err(CmdError::user("Nothing to switch to")),
    }
}

/// Ignore previews and background windows when recording visits.
fn record_repository(
    cx: &mut Cx<'_>,
    _: &[ned_core::value::Value],
) -> Result<ned_core::value::Value, CmdError> {
    let ed = cx.editor();
    let Some(view) = ned_core::list::target::selected_window(ed) else {
        return Ok(ned_core::value::Value::Nil);
    };
    let buffer = ned_core::view::buffer_of(ed, view)?;
    if ed.focused_frame().and_then(|f| ed.focused_view(f)) == Some(view)
        && ned_core::option::store::opt(ed, SWITCH_REPO_HISTORY, buffer, view)
        && let Some(mode) = ned_core::mode::named(ed, STATUS_MODE)
        && ed
            .buffers
            .get(buffer)
            .is_some_and(|b| ned_core::mode::def::derived_p(&ed.reg.modes, b.major, mode))
        && let Some(repo) = sections::repo_of(ed, buffer)
    {
        ed.ext
            .get_or_default::<StatusVisits>()
            .record(buffer, &repo.paths().worktree);
        let dir = repo.paths().worktree.to_string_lossy().into_owned();
        if cx
            .services()
            .store
            .history(REPO_HISTORY)
            .first()
            .is_none_or(|last| *last.value != *dir)
        {
            ned_core::prompt::history::add_once(cx, REPO_HISTORY, &dir);
        }
    }
    Ok(ned_core::value::Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let commands: [(&str, &str, AsyncRun); 7] = [
        (
            "git.log",
            "Pick a commit of the repository and show it. The commit at point is selected first.",
            |c, i, a| Box::pin(log(c, i, a)),
        ),
        (
            "git.log_file",
            "Pick a commit that changed a file and show its changes. The commit at point is the default when it changed the file. The file defaults \
             to the file at point.",
            |c, i, a| Box::pin(log_file(c, i, a)),
        ),
        (
            "git.log_line",
            "Pick a commit that changed the current line or the region's lines and show it. The commit at point is the default when it changed the selected lines.",
            |c, i, a| Box::pin(log_line(c, i, a)),
        ),
        (
            "git.status_pick",
            "Pick a changed or untracked file of the repository and visit it. The file defaults to the file at point.\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.",
            |c, i, a| Box::pin(status_pick(c, i, a)),
        ),
        (
            "git.branches_pick",
            "Pick a branch and check it out; a remote one gets a local tracking branch. The branch defaults \
             to the local or remote branch at point.",
            |c, i, a| Box::pin(branches_pick(c, i, a)),
        ),
        (
            "git.stash_pick",
            "Pick a stash and show it in the stash buffer. The stash defaults to the stash at point.",
            |c, i, a| Box::pin(stash_pick(c, i, a)),
        ),
        (
            "git.switch_repo",
            "Switch to an open git status buffer or a repository from history.\n\nOn empty input, \\<picker>\\[prompt.submit_input] selects the first row, the most recently visited other status buffer or repository.",
            |c, i, a| Box::pin(switch_repo(c, i, a)),
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    define_picker(
        reg,
        PickerDef {
            name: Arc::from("git-tracked-files"),
            build: Rc::new(build_tracked_files),
        },
    )?;
    crate::option_readers::install(reg)?;
    let owner = reg.unit();
    for kind in [
        EventKind::ViewBufferChanged,
        EventKind::FocusChanged,
        EventKind::BufferModeChanged,
    ] {
        reg.on(Subscription {
            id: SubId::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: ned_core::value::Callback::Rust(Rc::new(record_repository)),
            owner,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(candidates: &[Candidate]) -> Vec<&str> {
        texts_of(candidates)
    }

    #[test]
    fn commit_pickers_stream_the_entire_history() {
        for args in [log_args(&[]), log_args(&["--name-only", "--follow", "--"])] {
            assert!(
                !args
                    .iter()
                    .any(|arg| arg.to_string_lossy().starts_with("--max-count"))
            );
        }
    }

    #[test]
    fn returning_to_a_cached_commit_retires_the_pending_patch() {
        let commit = |oid: &str| Pick::Commit {
            oid: oid.into(),
            files: Vec::new(),
        };
        let a = commit("aaaa");
        let mut preview = PreviewState::default();
        preview.insert(preview_key(&a), Text::from("patch A"));
        assert!(preview.select(Some(&commit("bbbb"))).is_none());
        let reading = CancelToken::detached();
        let task = TaskHandle::new(Default::default(), CancelToken::detached());
        preview.task = Some((task.clone(), reading.clone()));
        assert_eq!(preview.select(Some(&a)).expect("cached").len(), 7);
        assert!(reading.is_cancelled());
        assert!(task.token().is_cancelled());
    }

    #[test]
    fn status_waits_for_both_paths_of_a_rename() {
        let mut decoder = RecordDecoder {
            boundary: complete_status,
            parse: Arc::new(parse_status),
            pending: Vec::new(),
        };
        let mut candidates = decoder.push(b" M a.txt\0R  new.txt\0ol").unwrap().unwrap().0;
        assert_eq!(candidates.len(), 1);
        let rest = decoder
            .push(b"d.txt\0?? tmp/n.txt\0D  gone.txt\0")
            .unwrap()
            .unwrap();
        candidates.extend(rest.0);
        assert_eq!(
            texts(&candidates),
            [" M a.txt", "R  new.txt", "?? tmp/n.txt", "D  gone.txt"]
        );
        assert_eq!(
            candidates
                .iter()
                .map(Candidate::completion_text)
                .collect::<Vec<_>>(),
            ["a.txt", "new.txt", "tmp/n.txt", "gone.txt"]
        );
    }
}
