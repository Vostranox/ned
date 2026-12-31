// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Revision and blob buffers. A full commit id lets the patch stream immediately. For a moving
//! name, wait for the headers to pin the commit before starting the patch.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use futures_util::future::{Either, join4, select};
use ned_base::{BufferId, CancelToken, FileLocation, Generation, Prio, Version, ViewId};
use ned_complete::session::{self, Choice, SessionSpec};
use ned_complete::source::fixed::StaticSource;
use ned_complete::source::{Candidate, Category};
use ned_core::buffer::{Buffer, BufferFlags, BufferSpec, kind};
use ned_core::command::Args;
use ned_core::compare;
use ned_core::compare::base::{Decoded, REVISIONS, decoded, revision_name, set_raw, short_rev};
use ned_core::edit::{Caps, Origin};
use ned_core::files::encoding::FileForm;
use ned_core::files::marks::GitText;
use ned_core::keymap::describe::KeyNames;
use ned_core::list::index::Visit;
use ned_core::list::target;
use ned_core::mode::ModeDef;
use ned_core::prompt::Asker;
use ned_core::redisplay::modeline::{SegmentCx, Span, define_rust_segment};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::{SectionState, SectionWriter};
use ned_core::value::Callback;
use ned_core::{AsyncCx, BufferKind, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
pub(crate) use ned_git::blobs::is_object_id as is_full_oid;
use ned_git::blobs::{BlobCache, MAX_BLOB};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::diff_model::DiffModel;
use ned_git::ops::RefsQuery;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::parse::refs::RefEntry;
use ned_git::{GitError, RepoHandle, RepoSnapshot, Scopes};
use ned_platform::fs::FileKind;
use ned_text::{HistoryPolicy, PreparedChange, Text};
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio_util::bytes::Bytes;

use crate::AsyncRun;
use crate::diff_buffer::{self, DIFF_MODE, DiffArgs, Loaded, Query, write_model};
use crate::log;
use crate::sections::{self, GitView, Readiness, SectionKind, SectionValue, mode_def};
use crate::status::{self, RefKind, Sections};

pub const REVISION_MODE: &str = "git-revision";

pub const BLOB_MODE: &str = "git-old-version";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rev {
    /// The requested name.
    pub rev: Arc<str>,
    pub files: Arc<[RepoPath]>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Headers {
    oid: String,
    short: String,
    /// The decorations as `%D` prints them.
    pub(crate) refs: Vec<String>,
    pub(crate) author: String,
    author_date: String,
    /// The author time, seconds since the epoch.
    pub(crate) author_time: i64,
    committer: String,
    commit_date: String,
    /// The full hash of its first parent.
    parent: Option<Arc<str>>,
    /// Full object ID and displayed summary, in commit order.
    parents: Vec<(String, String)>,
    contained: Vec<String>,
    follows: Option<String>,
    precedes: Option<String>,
    message: String,
}

impl Headers {
    pub(crate) fn oid(&self) -> &str {
        &self.oid
    }

    pub(crate) fn short(&self) -> &str {
        &self.short
    }

    pub(crate) fn parent_oid(&self, short: &str) -> Option<&str> {
        self.parents
            .iter()
            .find(|(oid, _)| oid.starts_with(short))
            .map(|(oid, _)| oid.as_str())
    }
}

/// An explicit visit by name whose headers will give us the immutable commit ID.
struct PendingVisit(Arc<str>);

struct HeaderRead {
    rev: Arc<str>,
    at: Generation,
    headers: Arc<Headers>,
}

/// Requested revision and the snapshot generation of its refs.
type Wanted = Option<(Arc<str>, Generation)>;

/// Visits and decorations must use the same revision as the patch on screen.
pub(crate) struct Revision {
    requested: Rev,
    args: DiffArgs,
    query: Query,
    headers: Option<Arc<Headers>>,
    pub(crate) model: Arc<DiffModel>,
}

fn displayed(ed: &Editor, b: BufferId) -> Option<Arc<Revision>> {
    let data = ed.buffers.get(b)?.ext.get::<SectionState>()?.data()?;
    Arc::clone(data).downcast().ok()
}

pub(crate) struct RevisionState {
    rev: Mutex<Rev>,
    args: Mutex<DiffArgs>,
    headers: Mutex<Option<HeaderRead>>,
    header_error: Mutex<Option<Arc<str>>>,
    wanted: watch::Sender<Wanted>,
    loaded: Arc<Loaded>,
    previous: Mutex<Weak<Revision>>,
}

impl RevisionState {
    /// Resolve a moving name once. Keep the last good pair while its replacement loads or fails.
    fn read(&self, repo: &RepoHandle, snapshot: &RepoSnapshot, rev: &Rev) -> Option<Arc<Revision>> {
        let headers = self.headers(&rev.rev, snapshot);
        let mut pinned = rev.clone();
        if let Some(h) = &headers {
            pinned.rev = Arc::from(h.oid());
        } else if !is_full_oid(&rev.rev) {
            return None;
        }
        let args = self.args.lock().clone();
        let mut query = args.apply(query_for(&pinned));
        if let Some(parent) = headers.as_ref().and_then(|h| h.parent.clone()) {
            query.revs.0 = parent;
        }
        let model = self.loaded.model(repo, snapshot, &query);
        let progress = model.progress();
        if progress.files == 0
            && !progress.succeeded
            && !progress.cancelled
            && let Some(old) = self.previous.lock().upgrade()
            && old.requested == *rev
            && old.query.revs.1 != pinned.rev
            && old.model.progress().succeeded
        {
            return Some(old);
        }
        Some(Arc::new(Revision {
            requested: rev.clone(),
            args,
            query,
            headers,
            model,
        }))
    }

    fn headers(&self, rev: &Arc<str>, snapshot: &RepoSnapshot) -> Option<Arc<Headers>> {
        // The branches and tags in the headers can change even for a fixed commit.
        let at = snapshot.refreshed(Scopes::HEAD | Scopes::REFS);
        let read = self
            .headers
            .lock()
            .as_ref()
            .filter(|read| read.rev == *rev)
            .map(|read| (read.at, Arc::clone(&read.headers)));
        let next = read
            .as_ref()
            .is_none_or(|(read_at, _)| *read_at < at)
            .then(|| (Arc::clone(rev), at));
        self.wanted.send_if_modified(|wanted| {
            if *wanted == next {
                return false;
            }
            *self.header_error.lock() = None;
            *wanted = next;
            true
        });
        read.map(|(_, headers)| headers)
    }
}

/// A full object id makes the patch independent of repository refreshes.
pub(crate) fn query_for(rev: &Rev) -> Query {
    let args = [
        "show",
        "--format=",
        "-p",
        "--diff-merges=first-parent",
        &rev.rev,
        "--",
    ];
    let parent = format!("{}^", rev.rev);
    let mut query = Query::new(&args, &format!("commit {}", rev.rev), false, (&parent, &rev.rev))
        .with_files(&rev.files.iter().map(RepoPath::to_os_string).collect::<Vec<_>>());
    if is_full_oid(&rev.rev) {
        query.depends = Scopes::empty();
    }
    query
}

struct RevisionBuffer(Arc<RevisionState>);

#[derive(Clone)]
struct BlobOf {
    worktree: PathBuf,
    file: PathBuf,
    rev: Arc<str>,
    name: Arc<str>,
    key: Arc<str>,
    purpose: Purpose,
}

/// The comparison a blob buffer was made for, in the buffer's extensions until that comparison opens.
struct MadeFor(VisitOrder);

struct RevisionView {
    sections: Sections,
    state: Arc<RevisionState>,
}

impl GitView for RevisionView {
    fn mode(&self) -> &str {
        REVISION_MODE
    }

    fn side_by_side(&self) -> Option<bool> {
        Some(self.sections.style().side_by_side)
    }

    fn with_layout(&self, on: bool) -> Option<Arc<dyn GitView>> {
        Some(Arc::new(Self {
            sections: self.sections.with_layout(on),
            state: self.state.clone(),
        }))
    }

    fn scopes(&self) -> Scopes {
        Scopes::HEAD | Scopes::REFS
    }

    fn retry_queries(&self, _cx: &mut Cx<'_>, _b: BufferId, _repo: &RepoHandle) {
        self.state.loaded.retry_cancelled();
    }

    fn query_error(&self) -> Option<Arc<str>> {
        self.state
            .header_error
            .lock()
            .clone()
            .or_else(|| self.state.loaded.error())
    }

    fn awaiting_replacement(&self) -> bool {
        self.state
            .previous
            .lock()
            .upgrade()
            .is_some_and(|doc| doc.args != *self.state.args.lock())
    }

    fn rendered(&self, cx: &mut Cx<'_>, b: BufferId) {
        let ed = cx.editor();
        *self.state.previous.lock() = displayed(ed, b).as_ref().map(Arc::downgrade).unwrap_or_default();
        self.state.loaded.installed(ed, b);
    }

    fn cancel_open(&self, ed: &mut Editor, b: BufferId) {
        if let Some(old) = displayed(ed, b) {
            let (mut rev, mut args) = (self.state.rev.lock(), self.state.args.lock());
            if *rev != old.requested || *args != old.args {
                ned_core::menu::engine::discard_drafts(ed, b);
                *rev = old.requested.clone();
                *args = old.args.clone();
            }
            // The cancelled visit may already have replaced the cached card.
            // Keep the installed one visible while its refs are rechecked.
            *self.state.headers.lock() = old.headers.as_ref().map(|headers| HeaderRead {
                rev: Arc::clone(&old.requested.rev),
                at: Generation::default(),
                headers: Arc::clone(headers),
            });
        }
        self.state.wanted.send_replace(None);
        self.state.header_error.lock().take();
        self.state.loaded.restore(diff_buffer::shown_model(ed, b));
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.ext.remove::<PendingVisit>();
        }
    }

    fn readiness(&self, repo: &RepoHandle, snapshot: &RepoSnapshot) -> Readiness {
        let doc = self.state.read(repo, snapshot, &self.state.rev.lock());
        let failed = self.state.header_error.lock().is_some();
        // A pinned patch can arrive before the card. Only a confirmed empty
        // commit needs the card as its first content.
        let Some(doc) = doc else {
            return Readiness::when(failed);
        };
        let progress = doc.model.progress();
        if progress.files == 0 && progress.succeeded {
            return Readiness::when(doc.headers.is_some() || failed);
        }
        diff_buffer::patch_readiness([progress])
    }

    fn build(
        &self,
        repo: &RepoHandle,
        snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError> {
        let s = &self.sections;
        s.error(w, snapshot);
        let doc = self.state.read(repo, snapshot, &self.state.rev.lock());
        if let Some(headers) = doc.as_ref().and_then(|d| d.headers.as_deref()) {
            write_headers(w, s, headers);
        } else if let Some(error) = self.state.header_error.lock().as_ref() {
            w.line(&format!("git failed: {error}"), Some(s.faces().error));
        }
        if let Some(doc) = doc {
            write_model(w, s, &doc.model, doc.args.stat());
            w.data(doc);
        }
        Ok(())
    }
}

fn write_headers(w: &mut SectionWriter, s: &Sections, h: &Headers) {
    let faces = s.faces();
    w.section("headers", &h.oid, |w| {
        for (name, kind) in labels(&h.refs) {
            let face = match kind {
                RefKind::Head | RefKind::Local => faces.branch_local,
                RefKind::Remote => faces.branch_remote,
                RefKind::Tag => faces.tag,
            };
            w.insert(&name, Some(face));
            w.insert(" ", None);
        }
        w.heading(&h.oid, Some(faces.hash));
        w.line(&format!("Author:     {}", h.author), None);
        w.line(&format!("AuthorDate: {}", h.author_date), None);
        w.line(&format!("Commit:     {}", h.committer), None);
        w.line(&format!("CommitDate: {}", h.commit_date), None);
        w.line("", None);
        for (_, parent) in &h.parents {
            w.line(&format!("Parent:     {parent}"), None);
        }
        if !h.contained.is_empty() {
            w.line(&format!("Contained:  {}", h.contained.join(" ")), None);
        }
        if let Some(follows) = &h.follows {
            w.line(&format!("Follows:    {follows}"), None);
        }
        if let Some(precedes) = &h.precedes {
            w.line(&format!("Precedes:   {precedes}"), None);
        }
        w.line("", None);
    });
    let mut lines = h.message.trim_end().lines();
    w.section("commit-message", "", |w| {
        w.heading(lines.next().unwrap_or(""), Some(faces.heading));
        for line in lines {
            w.line(line, None);
        }
        w.line("", None);
    });
}

pub(crate) fn labels(refs: &[String]) -> Vec<(String, RefKind)> {
    refs.iter()
        .map(|r| match r.strip_prefix("HEAD -> ") {
            Some(branch) => (branch, true),
            None => (r.as_str(), false),
        })
        .filter(|(r, _)| *r != "HEAD" && !r.ends_with("/HEAD"))
        .map(|(r, head)| {
            let (name, kind) = match r.strip_prefix("tag: ") {
                Some(tag) => (tag, RefKind::Tag),
                None if r.starts_with("refs/remotes/") => (r, RefKind::Remote),
                None if head => (r, RefKind::Head),
                None => (r, RefKind::Local),
            };
            (ned_git::parse::refs::short_name(name).to_owned(), kind)
        })
        .collect()
}

pub(crate) fn shown_headers(ed: &Editor, b: BufferId) -> Option<Arc<Headers>> {
    displayed(ed, b)?.headers.clone()
}

/// Field order must match `read_headers`, with the message last.
const HEADER_FORMAT: &str =
    "--format=%H%x00%D%x00%aN <%aE>%x00%ad%x00%cN <%cE>%x00%cd%x00%P%x00%at%x00%h%x00%B";

async fn read_headers(repo: &RepoHandle, rev: &str, cancel: &CancelToken) -> Result<Headers, CmdError> {
    let commit = format!("{rev}^{{commit}}");
    let out = run(
        repo,
        &[
            "log",
            "--no-walk",
            "--decorate=full",
            HEADER_FORMAT,
            &commit,
            "--",
        ],
        cancel,
    )
    .await?;
    let fields: Vec<&str> = out.splitn(10, '\0').collect();
    let field = |i: usize| fields.get(i).copied().unwrap_or("").to_owned();
    let parents: Vec<String> = field(6).split_whitespace().map(str::to_owned).collect();
    let mut headers = Headers {
        oid: field(0),
        refs: field(1)
            .split(", ")
            .filter(|r| !r.is_empty())
            .map(str::to_owned)
            .collect(),
        author: field(2),
        author_date: field(3),
        committer: field(4),
        commit_date: field(5),
        author_time: field(7).trim().parse().unwrap_or(0),
        short: field(8),
        message: field(9),
        parent: parents.first().map(|oid| Arc::from(oid.as_str())),
        ..Headers::default()
    };
    let oid = headers.oid.clone();
    let summaries = async {
        if parents.is_empty() {
            return Ok(String::new());
        }
        // `unsorted`: in the commit's order of its parents, not by date.
        let mut args = vec!["log", "--no-walk=unsorted", "--format=%h %s"];
        args.extend(parents.iter().map(String::as_str));
        args.push("--");
        run(repo, &args, cancel).await
    };
    let (summaries, contained, described, contains) = join4(
        summaries,
        run(
            repo,
            &["branch", "--format=%(refname:short)", "--contains", &oid],
            cancel,
        ),
        run(repo, &["describe", "--long", "--tags", &oid], cancel),
        run(repo, &["describe", "--contains", &oid], cancel),
    )
    .await;
    headers.parents = parents
        .into_iter()
        .zip(summaries?.lines().map(str::to_owned))
        .collect();
    headers.contained = contained.unwrap_or_default().lines().map(str::to_owned).collect();
    headers.follows = described.ok().and_then(|d| follows(d.trim()));
    headers.precedes = contains.ok().and_then(|d| precedes(d.trim()));
    Ok(headers)
}

/// `Follows:` from `describe --long --tags` (`v1.0-1-gabcdef0` → `v1.0 (1)`).
fn follows(described: &str) -> Option<String> {
    let mut parts = described.rsplitn(3, '-');
    let _hash = parts.next()?;
    let count = parts.next()?;
    let tag = parts.next()?;
    Some(format!("{tag} ({count})"))
}

/// `Precedes:` from `describe --contains` (`v1.1~3` → `v1.1 (3)`; the tagged commit itself: none).
fn precedes(described: &str) -> Option<String> {
    let (tag, distance) = described.split_once('~').unwrap_or((described, "0"));
    let distance = distance.split(['^', '~']).next().unwrap_or("0");
    (distance != "0").then(|| format!("{tag} ({distance})"))
}

async fn run(repo: &RepoHandle, args: &[&str], cancel: &CancelToken) -> Result<String, CmdError> {
    let out = repo
        .run(GitInvocation::read(args.iter().copied()), cancel.clone())
        .await
        .and_then(|out| out.checked(args.first().copied().unwrap_or("git")))
        .map_err(sections::git_error)?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn open_revision(cx: &mut Cx<'_>, repo: &RepoHandle, rev: Rev, how: Visit) -> Result<BufferId, CmdError> {
    open_revision_with(cx, repo, rev, how, None)
}

pub(crate) fn open_revision_with(
    cx: &mut Cx<'_>,
    repo: &RepoHandle,
    rev: Rev,
    how: Visit,
    args: Option<DiffArgs>,
) -> Result<BufferId, CmdError> {
    let (b, state) = revision_buffer(cx, repo)?;
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.ext.remove::<PendingVisit>();
        if how != Visit::Preview {
            if is_full_oid(&rev.rev) {
                crate::option_readers::remember(cx, repo, &rev.rev);
            } else if let Some(read) = state.headers.lock().as_ref().filter(|read| {
                read.rev == rev.rev && read.at == repo.snapshot().refreshed(Scopes::HEAD | Scopes::REFS)
            }) {
                crate::option_readers::remember(cx, repo, read.headers.oid());
            } else {
                buffer.ext.insert(PendingVisit(Arc::clone(&rev.rev)));
            }
        }
    }
    let mut changed = {
        let mut current = state.rev.lock();
        let changed = *current != rev;
        *current = rev;
        changed
    };
    if let Some(args) = args {
        let mut current = state.args.lock();
        changed |= *current != args;
        *current = args;
    }
    // Don't wait for a render to start the read. Reopening the same revision may skip it.
    state.loaded.retry_cancelled();
    state.read(repo, &repo.snapshot(), &state.rev.lock());
    if changed {
        ned_core::menu::engine::discard_drafts(cx.editor(), b);
        sections::request_render(cx.editor(), b);
    }
    sections::show_read(cx, b, how)?;
    Ok(b)
}

/// A newer request cancels the previous read. Hold the state weakly so closing the buffer stops the task.
fn read_wanted_headers(cx: &mut Cx<'_>, b: BufferId, repo: &RepoHandle, state: &Arc<RevisionState>) {
    let mut wanted = state.wanted.subscribe();
    let (repo, state) = (repo.clone(), Arc::downgrade(state));
    cx.spawn(
        ned_core::TaskScope::Detached,
        "git-revision-headers",
        move |core| {
            Box::pin(async move {
                loop {
                    let want = wanted.borrow_and_update().clone();
                    if let Some((rev, at)) = want {
                        let cancel = CancelToken::detached();
                        let read = {
                            let read = pin!(read_headers(&repo, &rev, &cancel));
                            let newer = pin!(wanted.changed());
                            match select(read, newer).await {
                                Either::Left((headers, _)) => Some(headers),
                                Either::Right((Ok(()), _)) => None,
                                Either::Right((Err(_), _)) => return,
                            }
                        };
                        match read {
                            Some(headers) => store_headers(&core, b, &state, rev, at, headers),
                            None => {
                                cancel.cancel();
                                continue;
                            }
                        }
                    }
                    if wanted.changed().await.is_err() {
                        return;
                    }
                }
            })
        },
    );
}

fn store_headers(
    core: &AsyncCx,
    b: BufferId,
    state: &Weak<RevisionState>,
    rev: Arc<str>,
    at: Generation,
    headers: Result<Headers, CmdError>,
) {
    let Some(state) = state.upgrade() else {
        return;
    };
    let _ = core.update(|cx| {
        if state.rev.lock().rev != rev || state.wanted.borrow().as_ref() != Some(&(Arc::clone(&rev), at)) {
            return;
        }
        *state.header_error.lock() = match headers {
            Ok(headers) => {
                if let Some(buffer) = cx.editor().buffers.get_mut(b)
                    && buffer
                        .ext
                        .get::<PendingVisit>()
                        .is_some_and(|visit| visit.0 == rev)
                {
                    buffer.ext.remove::<PendingVisit>();
                    if let Some(repo) = sections::repo_of(cx.editor(), b) {
                        crate::option_readers::remember(cx, &repo, headers.oid());
                    }
                }
                *state.headers.lock() = Some(HeaderRead {
                    rev,
                    at,
                    headers: Arc::new(headers),
                });
                None
            }
            Err(err) => Some(Arc::from(err.to_string())),
        };
        sections::request_render(cx.editor(), b);
    });
}

fn revision_buffer(cx: &mut Cx<'_>, repo: &RepoHandle) -> Result<(BufferId, Arc<RevisionState>), CmdError> {
    if let Some(b) = sections::find_view(cx.editor(), repo, REVISION_MODE)
        && let Some(state) = state_of(cx.editor(), b)
    {
        return Ok((b, state));
    }
    let loaded = Loaded::new(diff_buffer::models(cx));
    let state = Arc::new(RevisionState {
        rev: Mutex::new(Rev {
            rev: Arc::from("HEAD"),
            files: Arc::from([]),
        }),
        args: Mutex::new(DiffArgs::git_default()),
        headers: Mutex::new(None),
        header_error: Mutex::new(None),
        wanted: watch::Sender::new(None),
        loaded: Arc::clone(&loaded),
        previous: Mutex::default(),
    });
    let view = RevisionView {
        sections: Sections::new(cx.editor(), repo)?,
        state: Arc::clone(&state),
    };
    let name = format!("revision: {}", status::repo_name(repo));
    let b = sections::view_buffer(cx, repo, &name, Arc::new(view))?;
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.ext.insert(RevisionBuffer(Arc::clone(&state)));
        buffer
            .ext
            .insert(ned_core::view::pointer::OnHover(crate::revision_look::on_hover));
    }
    diff_buffer::follow(cx, b, &loaded, "git-diff-follow");
    read_wanted_headers(cx, b, repo, &state);
    Ok((b, state))
}

pub(crate) fn args_of(ed: &Editor, b: BufferId) -> Option<DiffArgs> {
    let state = state_of(ed, b)?;
    Some(displayed(ed, b).map_or_else(|| state.args.lock().clone(), |doc| doc.args.clone()))
}

pub(crate) fn refresh_with(cx: &mut Cx<'_>, repo: &RepoHandle, b: BufferId, args: DiffArgs) -> bool {
    let Some(state) = state_of(cx.editor(), b) else {
        return false;
    };
    sections::abandon_read(cx.editor(), b);
    ned_core::menu::engine::discard_drafts(cx.editor(), b);
    *state.args.lock() = args;
    state.loaded.retry_cancelled();
    state.read(repo, &repo.snapshot(), &state.rev.lock());
    sections::replace_read(cx.editor(), b);
    true
}

fn state_of(ed: &Editor, b: BufferId) -> Option<Arc<RevisionState>> {
    Some(Arc::clone(&ed.buffers.get(b)?.ext.get::<RevisionBuffer>()?.0))
}

pub(crate) fn model_for_render(ed: &Editor, b: BufferId) -> Option<Arc<DiffModel>> {
    state_of(ed, b)?.loaded.for_render()
}

/// The sides of the patch on screen, even during a refresh.
pub(crate) fn query_of(ed: &Editor, b: BufferId) -> Option<Query> {
    Some(displayed(ed, b)?.query.clone())
}

pub(crate) struct Commit {
    /// The full ID, fixed before the file prompt opens.
    pub oid: Arc<str>,
    /// The first parent's ID, `ID^` while headers load, or no listed parent.
    pub parent: Option<Arc<str>>,
}

impl Commit {
    pub fn shown(ed: &Editor, b: BufferId) -> Option<Self> {
        let doc = displayed(ed, b)?;
        Some(Self::of_patch(&doc.query, doc.headers.as_deref()))
    }

    fn of_patch(query: &Query, headers: Option<&Headers>) -> Self {
        let parent = match headers {
            Some(h) => h.parent.clone(),
            None => Some(Arc::clone(&query.revs.0)),
        };
        Self {
            oid: Arc::clone(&query.revs.1),
            parent,
        }
    }
}

pub(crate) fn requested_rev(ed: &Editor, b: BufferId) -> Option<Rev> {
    Some(state_of(ed, b)?.rev.lock().clone())
}

/// The commit on screen, or the requested revision before the first render.
pub fn shown_rev(ed: &Editor, b: BufferId) -> Option<Rev> {
    let Some(doc) = displayed(ed, b) else {
        return requested_rev(ed, b);
    };
    Some(Rev {
        rev: Arc::clone(&doc.query.revs.1),
        files: Arc::clone(&doc.requested.files),
    })
}

async fn prompt_refs(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
) -> Result<(Vec<RefEntry>, Asker), CmdError> {
    crate::menus::lookup_choices(core, inv, "Reading Git refs", async {
        // A literal revision is still usable when we cannot list the refs.
        let refs = repo
            .read(RefsQuery::new(Vec::<&str>::new()), inv.cancel.clone())
            .await;
        Ok(refs.unwrap_or_default())
    })
    .await
}

/// These operators cannot be part of a ref name. In particular the matcher
/// treats a trailing caret or tilde as a search style and can select the tip.
pub(crate) fn expression(input: &str) -> bool {
    commit_expression(input) || input.contains(':') || input.contains("..")
}

/// Commit pickers also match subjects. A colon in "fix: ..." is ordinary
/// search text, while `:/...` asks Git to search the history itself.
pub(crate) fn commit_expression(input: &str) -> bool {
    let rev = input.split_whitespace().next().unwrap_or_default();
    rev.starts_with(":/") || rev.contains(['^', '~']) || rev.contains("@{")
}

pub(crate) async fn read_rev(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
    default: Option<&str>,
) -> Result<Arc<str>, CmdError> {
    let point = crate::point::AtPoint::read(core, inv)?;
    let (refs, asker) = prompt_refs(core, inv, repo).await?;
    let revision = point.revision_in(refs.iter().map(RefEntry::short_name));
    let default = revision.as_deref().or(default);
    pick_revision(core, asker, repo, prompt, default, revisions(&refs)).await
}

pub(crate) async fn read_reflog(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
) -> Result<Arc<str>, CmdError> {
    let point = crate::point::AtPoint::read(core, inv)?;
    let (refs, asker) = prompt_refs(core, inv, repo).await?;
    let branch = point
        .full_ref()
        .filter(|name| !name.starts_with("refs/tags/") && refs.iter().any(|r| r.name == *name));
    let default = branch.or_else(|| repo.snapshot().head.full_name());
    let names = revisions(&refs);
    let default = default.as_deref().unwrap_or("HEAD");
    pick_revision(core, asker, repo, "Show reflog for", Some(default), names).await
}

async fn pick_revision(
    core: &AsyncCx,
    asker: Asker,
    repo: &RepoHandle,
    prompt: &str,
    default: Option<&str>,
    mut names: Vec<Candidate>,
) -> Result<Arc<str>, CmdError> {
    crate::menus::offer_default(&mut names, default, false);
    let label = match default {
        Some(default) => format!(
            "{} (default {default}): ",
            prompt.trim_end().trim_end_matches(':')
        ),
        None => prompt.to_owned(),
    };
    let source = Rc::new(StaticSource::new(REVISIONS, Category::Text, names));
    let spec = SessionSpec {
        prefer_input: Some(expression),
        history: Some(crate::option_readers::history_key(repo)),
        recent_history: Some(crate::option_readers::targets_key(repo)),
        default: default.map(Arc::from),
        ..SessionSpec::new(label, source)
    };
    let choice = session::pick(core, asker, spec).await?;
    let text = match choice {
        Choice::Candidate(candidate) => candidate.text,
        Choice::Input(text) => text,
    };
    let rev = match (text.trim(), default) {
        ("", Some(default)) => default,
        ("", None) => return Err(CmdError::user("Nothing selected")),
        (rev, _) => rev,
    };
    crate::menus::check_rev(rev)?;
    Ok(Arc::from(rev))
}

/// Keep distinct refs selectable even when their short names coincide.
fn revisions(refs: &[RefEntry]) -> Vec<Candidate> {
    let ambiguous =
        crate::branch::ambiguous_names(std::iter::once("HEAD").chain(refs.iter().map(RefEntry::short_name)));
    let name = |r: &RefEntry| {
        let short = r.short_name();
        if short.starts_with('-') || ambiguous.contains(short) {
            Candidate::new(r.name.as_str())
        } else {
            Candidate::new(short)
        }
    };
    std::iter::once(Candidate::new("HEAD"))
        .chain(refs.iter().map(name))
        .collect()
}

/// A visit or comparison. A newer request supersedes an open in progress. A refresh belongs
/// to the comparison that is already open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VisitOrder {
    Open(u64),
    Refresh { comparison: u64, side: BufferId },
}

#[derive(Default)]
struct VisitsBegun {
    latest: u64,
    opening: std::rc::Weak<ReadVisit>,
}

/// The source owns the visit from the first lookup until the destination opens.
pub(crate) struct ReadVisit {
    pub from: (ViewId, BufferId),
    pub how: Visit,
    pub order: VisitOrder,
    pub quit: CancelToken,
}

impl ReadVisit {
    pub fn begin(cx: &mut Cx<'_>, how: Visit) -> Result<Rc<Self>, CmdError> {
        let quit = CancelToken::quit_scoped(&cx.services().interrupt.quit);
        let ed = cx.editor();
        let view = target::selected_window(ed).ok_or(CmdError::Cancelled)?;
        let from = (view, ned_core::view::flushed_buffer_of(ed, view)?);
        let visit = Rc::new(Self {
            from,
            how,
            order: VisitOrder::begin(ed),
            quit,
        });
        ed.ext.get_or_default::<VisitsBegun>().opening = Rc::downgrade(&visit);
        Ok(visit)
    }

    pub fn pending(ed: &Editor) -> Option<Rc<Self>> {
        ed.ext.get::<VisitsBegun>()?.opening.upgrade()
    }

    pub fn check(&self, ed: &Editor) -> CmdResult {
        self.quit.check()?;
        self.order.check(ed)?;
        if target::selected_window(ed) != Some(self.from.0)
            || ned_core::view::buffer_of(ed, self.from.0).ok() != Some(self.from.1)
        {
            return Err(CmdError::Cancelled);
        }
        Ok(())
    }
}

impl VisitOrder {
    pub fn begin(ed: &mut Editor) -> VisitOrder {
        let begun = ed.ext.get_or_default::<VisitsBegun>();
        if let Some(pending) = begun.opening.upgrade() {
            pending.quit.cancel();
        }
        begun.latest += 1;
        Self::Open(begun.latest)
    }

    pub fn check(self, ed: &Editor) -> Result<(), CmdError> {
        let current = match self {
            Self::Open(n) => ed.ext.get::<VisitsBegun>().is_some_and(|begun| begun.latest == n),
            Self::Refresh { comparison, side } => compare::of_buffer(ed, side).is_some_and(|(c, _)| {
                c.id == comparison
                    && ed
                        .buffers
                        .get(side)
                        .is_some_and(|b| b.file.is_none() && !b.modified())
            }),
        };
        current.then_some(()).ok_or(CmdError::Cancelled)
    }

    /// This comparison takes over a buffer made for it or for a comparison still opening.
    pub fn claim(self, ed: &mut Editor, b: BufferId) {
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.ext.insert(MadeFor(self));
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FileVersion<'a> {
    pub repo: &'a RepoHandle,
    pub path: &'a RepoPath,
    /// The displayed revision. Two commits can have the same short hash.
    pub name: &'a str,
    /// The key for sharing buffers. An explicit visit by name keeps that name across refreshes.
    pub key: &'a str,
    /// The tree to read and check, resolved once for a named visit.
    pub rev: &'a str,
    pub purpose: Purpose,
    /// The checkout reader may cache index entries until the index timestamp changes.
    pub reader: Option<(&'a BlobCache, &'a Path)>,
}

/// Share only within a purpose. Comparisons close buffers and staging edits write to the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Visit,
    /// Decode both sides alike so encoding differences don't show up as edits.
    Compare(FileForm),
    /// A staging side or a copy made by the gutter. No other request can reuse it.
    Private,
}

impl Purpose {
    fn decode(self, bytes: &[u8]) -> Decoded {
        match self {
            Purpose::Compare(form) => decoded(bytes, form),
            Purpose::Visit | Purpose::Private => {
                let text = String::from_utf8_lossy(bytes);
                Decoded {
                    text: Text::from(text.as_ref()),
                    raw: matches!(text, std::borrow::Cow::Owned(_)),
                }
            }
        }
    }
}

impl FileVersion<'_> {
    pub async fn id_now(&self, quit: &CancelToken) -> Result<Option<Arc<str>>, CmdError> {
        match self.reader.filter(|_| self.rev != INDEX) {
            Some((reader, path)) => reader
                .entry(self.rev, path, quit.clone())
                .await
                .map(|entry| entry.map(|entry| entry.oid))
                .map_err(sections::git_error),
            None => Ok(held_at(self.repo, self.rev, self.path, quit.clone())
                .await?
                .file()),
        }
    }
}

pub(crate) struct BlobRead {
    /// Its object id; `None` for an empty text in place of a file the revision does not have.
    pub oid: Option<Arc<str>>,
    pub bytes: Bytes,
    /// Whether the blob was read from a commit's full id and cannot change.
    pub lasting: bool,
}

enum Fill {
    New(Text),
    Change(BufferId, PreparedChange),
    Same(BufferId),
}

/// Returns the buffer and whether the request owns it, or `None` if `read` found no file.
/// Retry if the blob or buffer changed during preparation. A superseded request must never
/// replace the newer request's text.
pub(crate) async fn show_version(
    core: &AsyncCx,
    order: VisitOrder,
    version: FileVersion<'_>,
    quit: &CancelToken,
    mut read: impl AsyncFnMut() -> Result<Option<BlobRead>, CmdError>,
) -> Result<Option<(BufferId, bool)>, CmdError> {
    loop {
        let Some(prepared) = prepare_version(core, order, version, quit, &mut read).await? else {
            return Ok(None);
        };
        let shown = prepared.try_install(core, quit)?;
        if shown.is_some() {
            return Ok(shown);
        }
    }
}

/// A comparison can prepare both sides before it changes either buffer.
pub(crate) struct PreparedVersion {
    order: VisitOrder,
    of: BlobOf,
    path: RepoPath,
    held: Option<(BufferId, Version)>,
    prepared: Fill,
    raw: bool,
}

fn blob_target(ed: &mut Editor, order: VisitOrder, of: &BlobOf) -> Option<(BufferId, Version, Text)> {
    let b = match order {
        VisitOrder::Open(_) => find_blob(ed, of)?,
        VisitOrder::Refresh { side, .. } => side,
    };
    ed.flush(b);
    let buffer = ed.buffers.get(b)?;
    Some((b, buffer.version(), buffer.text().clone()))
}

pub(crate) async fn prepare_version(
    core: &AsyncCx,
    order: VisitOrder,
    version: FileVersion<'_>,
    quit: &CancelToken,
    mut read: impl AsyncFnMut() -> Result<Option<BlobRead>, CmdError>,
) -> Result<Option<PreparedVersion>, CmdError> {
    let worktree = &version.repo.paths().worktree;
    let key: Arc<str> = Arc::from(version.key);
    let shared = |s: &str| {
        if s == version.key {
            Arc::clone(&key)
        } else {
            Arc::from(s)
        }
    };
    let of = BlobOf {
        worktree: worktree.clone(),
        file: version.path.under(worktree),
        name: shared(version.name),
        rev: shared(version.rev),
        key,
        purpose: version.purpose,
    };
    loop {
        let Some(BlobRead { oid, bytes, lasting }) = read().await? else {
            return Ok(None);
        };
        let found = core.update(|cx| {
            order.check(cx.editor())?;
            Ok::<_, CmdError>(blob_target(cx.editor(), order, &of))
        })??;
        let held = found.as_ref().map(|(b, at, _)| (*b, *at));
        let purpose = version.purpose;
        let (prepared, raw) = core
            .services()
            .cpu
            .run(Prio::Interactive, quit.clone(), move |_| {
                let Decoded { text: new, raw } = purpose.decode(&bytes);
                let fill = match found {
                    None => Fill::New(new),
                    Some((b, _, old)) if old == new => Fill::Same(b),
                    Some((b, at, old)) => Fill::Change(b, PreparedChange::from_text(&old, at, new)),
                };
                (fill, raw)
            })
            .await
            .map_err(|_| CmdError::Cancelled)?;
        if !lasting && version.id_now(quit).await? != oid {
            continue;
        }
        return Ok(Some(PreparedVersion {
            order,
            of,
            path: version.path.clone(),
            held,
            prepared,
            raw,
        }));
    }
}

impl PreparedVersion {
    pub(crate) fn try_install(
        self,
        core: &AsyncCx,
        quit: &CancelToken,
    ) -> Result<Option<(BufferId, bool)>, CmdError> {
        core.update(|cx| {
            quit.check().map_err(|_| CmdError::Cancelled)?;
            if !self.current(cx.editor())? {
                return Ok(None);
            }
            self.install(cx).map(Some)
        })?
    }

    pub(crate) fn current(&self, ed: &mut Editor) -> Result<bool, CmdError> {
        let held = blob_target(ed, self.order, &self.of).map(|(b, at, _)| (b, at));
        self.order.check(ed)?;
        Ok(held == self.held)
    }

    /// Check every destination in the same editor update before installing any of them.
    pub(crate) fn install(self, cx: &mut Cx<'_>) -> Result<(BufferId, bool), CmdError> {
        let Self {
            order,
            of,
            path,
            prepared,
            raw,
            ..
        } = self;
        let (b, new) = match prepared {
            Fill::Same(b) => (b, false),
            Fill::Change(b, change) => {
                cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
                    .map_err(|err| CmdError::user(err.to_string()))?
                    .apply_prepared(change)
                    .map_err(|err| err.on_stale(|| CmdError::Cancelled))?;
                mark_as_git_holds(cx, b);
                (b, false)
            }
            Fill::New(text) => (set_up_blob(cx, &path, of.clone(), text)?, true),
        };
        let ed = cx.editor();
        if let Some(buffer) = ed.buffers.get_mut(b) {
            set_raw(buffer, raw);
            // Only a history walk knows a checkout name for this visit.
            buffer.ext.remove::<CheckoutPath>();
            if let Some(shown) = buffer.ext.get_mut::<BlobOf>() {
                shown.rev = Arc::clone(&of.rev);
                if shown.file != of.file {
                    shown.file.clone_from(&of.file);
                    if let Some(dir) = of.file.parent() {
                        buffer.dir = dir.to_owned();
                    }
                    ed.buffers.rename_derived(b, &blob_name(&path, &of.name));
                    sections::update_mode_line(ed, b);
                }
            }
        }
        if of.purpose == Purpose::Visit || matches!(order, VisitOrder::Refresh { .. }) {
            return Ok((b, new));
        }
        let own = new
            || cx
                .editor()
                .buffers
                .get(b)
                .is_some_and(|buf| buf.ext.get::<MadeFor>().is_some());
        if own {
            order.claim(cx.editor(), b);
        }
        Ok((b, own))
    }
}

fn made_for(ed: &Editor, order: VisitOrder) -> Vec<BufferId> {
    ed.buffers
        .iter()
        .filter(|(_, buffer)| buffer.ext.get::<MadeFor>().is_some_and(|made| made.0 == order))
        .map(|(b, _)| b)
        .collect()
}

/// The comparison `order` opened: from now on it closes its buffers itself.
pub(crate) fn comparison_opened(ed: &mut Editor, order: VisitOrder) {
    for b in made_for(ed, order) {
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.ext.remove::<MadeFor>();
        }
    }
}

/// Leave buffers that a window or a newer comparison has since claimed.
pub(crate) fn comparison_failed(ed: &mut Editor, order: VisitOrder) {
    let overtaken = order.check(ed).is_err();
    for b in made_for(ed, order) {
        let used = ed.view_showing(b).is_some() || compare::of_buffer(ed, b).is_some();
        if overtaken && used {
            if let Some(buffer) = ed.buffers.get_mut(b) {
                buffer.ext.remove::<MadeFor>();
            }
        } else {
            ed.kill_buffer(b);
        }
    }
}

/// Different worktrees can give unrelated blobs the same buffer name.
fn find_blob(ed: &Editor, of: &BlobOf) -> Option<BufferId> {
    if of.purpose == Purpose::Private {
        return None;
    }
    ed.buffers.iter().find_map(|(b, buffer)| {
        let shown = buffer.ext.get::<BlobOf>()?;
        (buffer.file.is_none()
            && !buffer.modified()
            && shown.purpose == of.purpose
            && shown.file == of.file
            && shown.worktree == of.worktree
            && shown.key == of.key
            && (of.purpose == Purpose::Visit || shown.rev == of.rev))
            .then_some(b)
    })
}

pub fn private_blob_buffer(
    cx: &mut Cx<'_>,
    worktree: &Path,
    path: &RepoPath,
    rev: &str,
    text: Text,
) -> Result<BufferId, CmdError> {
    let rev = Arc::from(rev);
    let of = BlobOf {
        worktree: worktree.to_owned(),
        file: path.under(worktree),
        key: Arc::clone(&rev),
        name: Arc::clone(&rev),
        rev,
        purpose: Purpose::Private,
    };
    set_up_blob(cx, path, of, text)
}

/// A blob uses the file's mode for display only, without hooks or a language server.
fn set_up_blob(cx: &mut Cx<'_>, path: &RepoPath, of: BlobOf, text: Text) -> Result<BufferId, CmdError> {
    let name = blob_name(path, &of.name);
    let file = of.file.clone();
    let dir = file
        .parent()
        .map_or_else(|| of.worktree.clone(), Path::to_path_buf);
    let spec = BufferSpec {
        history: HistoryPolicy::None,
        ..BufferSpec::new(&name, BufferKind::Special)
            .tool(kind::GIT)
            .in_dir(dir)
            .with_text(text.clone())
            .with_flags(BufferFlags::READ_ONLY)
    };
    let ed = cx.editor();
    let b = ed.create_buffer(spec);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(of);
        buffer.ext.insert(GitText);
        if buffer
            .name()
            .strip_prefix(&name)
            .is_some_and(|rest| rest.starts_with('<'))
        {
            // The other buffer can close first, freeing the plain name.
            ed.buffers.rename_derived(b, &name);
        }
    }
    if let Some(mode) = ned_core::mode::detect::detect(ed, Some(&file), &text) {
        ned_core::mode::activate::set_major_for_display(cx, b, mode)
            .map_err(|err| CmdError::user(err.to_string()))?;
    }
    if let Some(blob) = ned_core::mode::named(cx.editor(), BLOB_MODE) {
        ned_core::mode::activate::set_minor(cx, b, blob, true, Default::default())
            .map_err(|err| CmdError::user(err.to_string()))?;
    }
    sections::update_mode_line(cx.editor(), b);
    Ok(b)
}

pub(crate) fn shown_name(rev: &str) -> Arc<str> {
    match rev.strip_suffix('^').filter(|oid| is_full_oid(oid)) {
        Some(oid) => format!("{}^", short_rev(oid)).into(),
        None => Arc::from(short_rev(rev)),
    }
}

pub(crate) fn blob_name(path: &RepoPath, rev: &str) -> String {
    revision_name(&path.label(), blob_rev(rev))
}

fn blob_rev(rev: &str) -> &str {
    if rev == INDEX { "index" } else { short_rev(rev) }
}

/// A provider write leaves the blob in sync with Git, so the comparison can still close it.
pub(crate) fn mark_as_git_holds(cx: &mut Cx<'_>, b: BufferId) {
    ned_core::edit::commit::commit_buffer(cx, b);
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.set_unmodified();
    }
}

/// `None` means a submodule. A missing file is an error. A quiet read can still be fetching a blob.
pub(crate) async fn read_blob(
    repo: &RepoHandle,
    rev: &str,
    path: &RepoPath,
    quit: CancelToken,
) -> Result<Option<BlobRead>, CmdError> {
    let oid = match held_at(repo, rev, path, quit.clone()).await? {
        Held::File(oid) => oid,
        Held::Module => return Ok(None),
        Held::Conflict => {
            return Err(CmdError::user(format!(
                "{} has a conflict: the index holds its sides, not one file",
                path.label()
            )));
        }
        Held::NoFile => return Err(no_file(rev, path)),
    };
    let bytes = BlobCache::shared(repo)
        .interactive()
        .fetch(&oid, quit)
        .await
        .map_err(|err| read_error(err, rev, path))?;
    let lost = || {
        CmdError::user(format!(
            "Git cannot find the contents of {} ({oid})",
            path.label()
        ))
    };
    let bytes = bytes.ok_or_else(lost)?;
    Ok(Some(BlobRead {
        oid: Some(oid),
        bytes,
        lasting: is_full_oid(rev),
    }))
}

pub(crate) fn read_error(err: GitError, rev: &str, path: &RepoPath) -> CmdError {
    match err {
        GitError::BlobTooLarge { .. } => CmdError::user(format!(
            "{} in {} is over {} MiB: too large to open",
            path.label(),
            side_name(rev),
            MAX_BLOB >> 20
        )),
        err => sections::git_error(err),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Held {
    File(Arc<str>),
    Module,
    Conflict,
    /// A folder or nothing.
    NoFile,
}

impl Held {
    fn file(self) -> Option<Arc<str>> {
        match self {
            Held::File(oid) => Some(oid),
            _ => None,
        }
    }
}

/// Let Git resolve the path so sparse indexes and partial clones work too.
pub(crate) async fn held_at(
    repo: &RepoHandle,
    rev: &str,
    path: &RepoPath,
    quit: CancelToken,
) -> Result<Held, CmdError> {
    let words = |words: &[&str]| -> Vec<OsString> { words.iter().map(OsString::from).collect() };
    let (command, mut args) = if rev == INDEX {
        ("ls-files", words(&["ls-files", "--stage", "-z", "--"]))
    } else {
        ("ls-tree", words(&["ls-tree", "-z", "--full-tree", rev, "--"]))
    };
    args.push(path.to_os_string());
    let rows = repo
        .run(GitInvocation::read(args).without_silence_limit(), quit)
        .await
        .and_then(|out| out.complete_stdout(command))
        .map_err(sections::git_error)?;
    Ok(listed(&rows, path))
}

/// `ls-tree` gives `MODE TYPE OID<TAB>PATH`, `ls-files --stage` gives `MODE OID STAGE<TAB>PATH`.
fn listed(rows: &[u8], path: &RepoPath) -> Held {
    for row in rows.split(|&b| b == 0) {
        let Some(tab) = row.iter().position(|&b| b == b'\t') else {
            continue;
        };
        if RepoPath::from_bytes(&row[tab + 1..]) != *path {
            continue;
        }
        let entry = String::from_utf8_lossy(&row[..tab]);
        match entry.split(' ').collect::<Vec<_>>()[..] {
            [_, _, "1" | "2" | "3"] => return Held::Conflict,
            ["160000", ..] => return Held::Module,
            [_, "blob", oid] | [_, oid, "0"] => return Held::File(Arc::from(oid)),
            _ => {}
        }
    }
    Held::NoFile
}

fn no_file(rev: &str, path: &RepoPath) -> CmdError {
    CmdError::user(format!("{} is not a file in {}", path.label(), side_name(rev)))
}

pub(crate) async fn module_dir(
    core: &AsyncCx,
    repo: &RepoHandle,
    rev: &str,
    path: &RepoPath,
) -> Result<PathBuf, CmdError> {
    let dir = path.under(&repo.paths().worktree);
    let vfs = Arc::clone(&core.services().vfs);
    if vfs.stat(&dir).await.is_ok_and(|stat| stat.kind == FileKind::Dir) {
        return Ok(dir);
    }
    Err(no_file(rev, path))
}

fn side_name(rev: &str) -> &str {
    if rev == INDEX { "the index" } else { short_rev(rev) }
}

pub(crate) const WORKTREE: &str = "{worktree}";

pub(crate) const INDEX: &str = "{index}";

/// A historical path may now belong to a submodule. Its blob still belongs to the original worktree.
pub(crate) fn blob_worktree(ed: &Editor, b: BufferId) -> Option<&Path> {
    Some(&ed.buffers.get(b)?.ext.get::<BlobOf>()?.worktree)
}

pub(crate) fn blob_request(ed: &Editor, b: BufferId) -> Option<&str> {
    Some(&ed.buffers.get(b)?.ext.get::<BlobOf>()?.key)
}

/// The file and the revision to offer in a prompt. A merge-base label is not a Git operand.
pub(crate) fn blob_of(ed: &Editor, b: BufferId) -> Option<(PathBuf, Arc<str>)> {
    blob_at_point(ed.buffers.get(b)?)
}

/// Display prefix for the old side of a three-dot diff.
pub(crate) const MERGE_BASE: &str = "merge-base ";

/// The file under its work tree and the revision that supplied its text.
pub(crate) fn blob_source(ed: &Editor, b: BufferId) -> Option<(PathBuf, Arc<str>)> {
    let buffer = ed.buffers.get(b)?;
    let of = buffer.ext.get::<BlobOf>()?;
    Some((of.file.clone(), Arc::clone(&of.rev)))
}

pub(crate) fn blob_at_point(buffer: &Buffer) -> Option<(PathBuf, Arc<str>)> {
    let of = buffer.ext.get::<BlobOf>()?;
    let rev = if of.key.starts_with(MERGE_BASE) {
        &of.rev
    } else {
        &of.key
    };
    Some((of.file.clone(), Arc::clone(rev)))
}

fn offset_args(from: &str, to: &str) -> Option<Vec<String>> {
    if from == to {
        return None;
    }
    let args: Vec<&str> = match (from, to) {
        (WORKTREE, INDEX) => vec!["-R"],
        (WORKTREE, rev) => vec!["-R", rev],
        (INDEX, WORKTREE) => vec![],
        (INDEX, rev) => vec!["-R", "--cached", rev],
        (rev, WORKTREE) => vec![rev],
        (rev, INDEX) => vec!["--cached", rev],
        (rev, other) => vec![rev, other],
    };
    Some(args.into_iter().map(str::to_owned).collect())
}

/// Map a one-based line through a unified diff, including additions immediately before it.
fn offset_line(diff: &str, line: u32) -> u32 {
    let mut offset: i64 = 0;
    let mut rows = diff.lines();
    while let Some(row) = rows.next() {
        let Some((from_start, from_len, to_len)) = hunk_header(row) else {
            continue;
        };
        // A hunk that only adds (`-N,0`, as with `diff.context=0`) adds after its line N.
        if from_start > line || (from_len == 0 && from_start == line) {
            break;
        }
        if from_start + from_len < line {
            offset += i64::from(to_len) - i64::from(from_len);
            continue;
        }
        let mut rest = line - from_start;
        for row in rows.by_ref() {
            match (row.chars().next(), rest) {
                // Count insertions before the target line even when no old lines remain to skip.
                (Some('+'), _) => offset += 1,
                (_, 0) => break,
                (Some(' '), _) => rest -= 1,
                (Some('-'), _) => {
                    offset -= 1;
                    rest -= 1;
                }
                _ => {}
            }
        }
        break;
    }
    u32::try_from((i64::from(line) + offset).max(1)).unwrap_or(line)
}

/// A hunk header's old start, old length and new length (a length git leaves out is 1).
fn hunk_header(row: &str) -> Option<(u32, u32, u32)> {
    let ranges = row.strip_prefix("@@ -")?.split(" @@").next()?;
    let (from, to) = ranges.split_once(" +")?;
    let range = |r: &str| -> Option<(u32, u32)> {
        match r.split_once(',') {
            Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (from_start, from_len) = range(from)?;
    let (_, to_len) = range(to)?;
    Some((from_start, from_len, to_len))
}

/// Map a zero-based line between revisions. Keep it unchanged on failure or cancellation.
pub(crate) async fn line_at(
    repo: &RepoHandle,
    from: &str,
    to: &str,
    (path, destination): (&RepoPath, &RepoPath),
    line: u32,
    cancel: CancelToken,
) -> u32 {
    let Some(args) = offset_args(from, to) else {
        return line;
    };
    let mut args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if path != destination {
        args.extend(["--find-renames".into(), "--".into(), path.to_os_string()]);
    } else {
        args.push("--".into());
    }
    args.push(destination.to_os_string());
    line_through(repo, args, line, cancel).await
}

/// Zero-based, as in [`line_at`].
pub(crate) async fn line_between(
    repo: &RepoHandle,
    from: &str,
    to: &str,
    line: u32,
    cancel: CancelToken,
) -> u32 {
    line_through(repo, vec![from.into(), to.into()], line, cancel).await
}

async fn line_through(repo: &RepoHandle, args: Vec<OsString>, line: u32, cancel: CancelToken) -> u32 {
    let mut argv: Vec<OsString> = ["diff", "--no-ext-diff", "--no-color"].map(Into::into).into();
    argv.extend(args);
    let diff = repo
        .run(GitInvocation::read(argv), cancel)
        .await
        .and_then(|out| out.complete_stdout("diff"));
    match diff {
        Ok(diff) => offset_line(&String::from_utf8_lossy(&diff), line + 1) - 1,
        Err(_) => line,
    }
}

async fn show_commit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = diff_buffer::repo_here(&core, &inv).await?;
    let args = diff_buffer::diff_args(&core, &inv)?;
    let rev = read_rev(&core, &inv, &repo, "Show commit: ", Some("HEAD")).await?;
    let rev = Rev {
        rev,
        files: Arc::from([]),
    };
    core.update(|cx| open_revision_with(cx, &repo, rev, Visit::Other, Some(args)).map(drop))?
}

/// Show the commit with the log's file filter, including when the log follows renames.
async fn visit_commit(core: AsyncCx, b: BufferId, value: SectionValue, how: Visit) -> CmdResult {
    let rev = value.rev.ok_or_else(|| CmdError::user("Nothing to visit here"))?;
    let (repo, files) = core.read(|r| {
        let ed = r.editor();
        (sections::repo_of(ed, b), log::files_at(ed, b, &rev))
    })?;
    let repo = repo.ok_or_else(|| CmdError::user("Not a git buffer"))?;
    let rev = Rev {
        rev,
        files: files.into(),
    };
    let how = if how == Visit::Here { Visit::Other } else { how };
    core.update(|cx| open_revision(cx, &repo, rev, how).map(drop))?
}

/// Returns the file, the blob revision or `WORKTREE`, and the line at point.
pub(crate) fn position_here(
    ed: &Editor,
    inv: &Invocation,
    repo: &RepoHandle,
) -> Option<(RepoPath, Arc<str>, u32)> {
    let buffer = ed.buffers.get(inv.buffer)?;
    let (file, rev) = match blob_source(ed, inv.buffer) {
        Some((file, rev)) => (file, rev),
        None => (buffer.file.as_ref()?.path.clone(), Arc::from(WORKTREE)),
    };
    let path = crate::point::relative_path(&file, &repo.paths().worktree)?;
    let line = buffer.text().line_of(ed.views.get(inv.view)?.sels.primary().head);
    Some((path, rev, line))
}

async fn find_file(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = diff_buffer::repo_here(&core, &inv).await?;
    let (point, here) = core.update(|cx| {
        let ed = cx.editor();
        let point = crate::point::AtPoint::in_view(ed, inv.buffer, inv.view);
        (point, position_here(ed, &inv, &repo))
    })?;
    let name = read_find_rev(&core, &inv, &repo, &point).await?;
    let worktree = repo.paths().worktree.clone();
    let visited = point.relative_file(&worktree);
    let prompt = if &*name == WORKTREE {
        "Find file".to_owned()
    } else {
        format!("Find file from {name}")
    };
    let (rev, path, location) = read_file(&core, &inv, &repo, &name, &prompt, visited.as_ref()).await?;
    let order = core.update(|cx| VisitOrder::begin(cx.editor()))?;
    // The input gate may have detached the invocation meanwhile; the interrupt key still stops these reads.
    let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
    let from = here.filter(|(from, ..)| location.is_none() && *from == path);
    let mapped = async || match &from {
        Some((_, from_rev, line)) => {
            let line = line_at(&repo, from_rev, &rev, (&path, &path), *line, quit.clone()).await;
            quit.check().map_err(|_| CmdError::Cancelled)?;
            Ok(Some(FileLocation::Point {
                line: line.saturating_add(1),
                column: 1,
            }))
        }
        None => Ok::<_, CmdError>(location),
    };
    if rev == WORKTREE {
        let (file, location) = (path.under(&worktree), mapped().await?);
        core.read(|r| order.check(r.editor()))??;
        return ned_core::files::visit::find_at(&core, inv.view, &file, location, &inv.cancel)
            .await
            .map(drop);
    }
    let version = FileVersion {
        repo: &repo,
        path: &path,
        name: &name,
        key: &name,
        rev: &rev,
        purpose: Purpose::Visit,
        reader: None,
    };
    let mut at = None;
    let shown = show_version(&core, order, version, &quit, async || {
        // Fetch the blob first in partial clones so line mapping needn't wait for the network.
        let blob = read_blob(&repo, &rev, &path, quit.clone()).await?;
        if blob.is_some() {
            at = mapped().await?;
        }
        Ok(blob)
    })
    .await?;
    let Some((buffer, _)) = shown else {
        let dir = module_dir(&core, &repo, &name, &path).await?;
        core.read(|r| order.check(r.editor()))??;
        return ned_core::files::visit::find_at(&core, inv.view, &dir, None, &inv.cancel)
            .await
            .map(drop);
    };
    core.update(|cx| {
        order.check(cx.editor())?;
        let view = ned_core::list::target::show(cx, buffer, Visit::Here)?;
        if let Some(at) = at {
            ned_core::files::location::apply(at, cx.editor(), view, buffer);
        }
        Ok(())
    })?
}

async fn read_find_rev(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    point: &crate::point::AtPoint,
) -> Result<Arc<str>, CmdError> {
    let (refs, asker) = prompt_refs(core, inv, repo).await?;
    let at_point = point
        .revision_in(refs.iter().map(RefEntry::short_name))
        .map(|name| name.into_owned());
    let default = at_point
        .or_else(|| Some(crate::branch::branch_rev(&repo.branch()?).into_owned()))
        .map(Arc::<str>::from);
    let mut names: Vec<Candidate> = [WORKTREE, INDEX].into_iter().map(Candidate::new).collect();
    names.extend(revisions(&refs));
    crate::menus::offer_default(&mut names, default.as_deref(), false);
    let source = Rc::new(StaticSource::new(REVISIONS, Category::Text, names));
    let label = match &default {
        Some(default) => format!("Find file from revision (default {default}): "),
        None => "Find file from revision: ".to_owned(),
    };
    let spec = SessionSpec {
        prefer_input: Some(expression),
        history: Some(crate::option_readers::history_key(repo)),
        recent_history: Some(crate::option_readers::targets_key(repo)),
        default: default.clone(),
        ..SessionSpec::new(label, source)
    };
    let rev = match session::pick(core, asker, spec).await? {
        Choice::Candidate(c) => c.text,
        Choice::Input(text) if !text.trim().is_empty() => Arc::from(text.trim()),
        Choice::Input(_) => default.ok_or_else(|| CmdError::user("Nothing selected"))?,
    };
    crate::menus::check_rev(&rev)?;
    Ok(rev)
}

/// Resolve a visit once so the file list, line mapping and contents use the same tree.
pub(crate) async fn visit_tree(
    repo: &RepoHandle,
    name: &str,
    quit: &CancelToken,
) -> Result<String, CmdError> {
    if matches!(name, INDEX | WORKTREE) || is_full_oid(name) {
        return Ok(name.to_owned());
    }
    // Peel tags, but leave a path or a commit search after a colon intact.
    let peeled = (!name.contains(':')).then(|| format!("{name}^{{}}"));
    crate::safety::object_with_cancel(repo, peeled.as_deref().unwrap_or(name), quit)
        .await?
        .ok_or_else(|| CmdError::user(format!("{name} names no commit")))
}

async fn read_file(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    name: &str,
    prompt: &str,
    visited: Option<&RepoPath>,
) -> Result<(String, RepoPath, Option<FileLocation>), CmdError> {
    let activity = ned_core::redisplay::modeline::RunningActivity::begin(
        core,
        "git files",
        format!("Listing files in {name}"),
    )?;
    let tree = visit_tree(repo, name, &inv.cancel).await?;
    let list = async |args: &[&str]| {
        repo.run(GitInvocation::read(args.iter().copied()), inv.cancel.clone())
            .await
            .and_then(|out| out.complete_stdout(args[0]))
            .map_err(sections::git_error)
    };
    let args: &[&str] = match tree.as_str() {
        INDEX => &["ls-files", "-z", "--cached", "--deduplicate"],
        WORKTREE => &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--deduplicate",
        ],
        rev => &["ls-tree", "-z", "--full-tree", "-r", "--name-only", rev],
    };
    let listed = list(args).await?;
    let deleted = if tree == WORKTREE {
        list(&["ls-files", "-z", "--deleted"]).await?
    } else {
        Bytes::new()
    };
    let missing: rustc_hash::FxHashSet<_> = deleted.split(|&b| b == 0).collect();
    let files: Vec<_> = listed
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty() && !missing.contains(p))
        .map(RepoPath::from_bytes)
        .collect();
    drop(activity);
    let (path, location) =
        crate::pickers::choose_file_at(core, inv, prompt, files, visited, Some(&repo.paths().worktree))
            .await?;
    Ok((tree, path, location))
}

/// The mode line can name the destination while the checkout is unchanged.
/// Visits verify the history with Git even if the snapshot hasn't caught up yet.
#[derive(Clone)]
pub(crate) struct CheckoutPath {
    pub path: RepoPath,
    pub head: Option<String>,
}

fn blob_segment(cx: &SegmentCx<'_>) -> Vec<Span> {
    let Some(of) = cx.buffer.ext.get::<BlobOf>() else {
        return Vec::new();
    };
    let name = match cx.buffer.ext.get::<CheckoutPath>() {
        Some(tip)
            if tip.head.is_some()
                && sections::repo_of(cx.editor, cx.view.buffer)
                    .is_some_and(|repo| repo.snapshot().head.oid == tip.head) =>
        {
            tip.path.heading()
        }
        Some(_) => "working file".into(),
        None => of.file.file_name().unwrap_or_default().to_string_lossy(),
    };
    let rev = blob_rev(&of.name);
    let visit = KeyNames::in_view(cx.editor, cx.view.id).key("git.blob_visit_file");
    vec![Span::new(format!("{rev}  {visit} visits {name}"), &[])]
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let diff = ned_core::mode::named(reg.editor(), DIFF_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the diff mode is not defined")))?;
    let owner = reg.unit();
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Revision")),
        teardown: Some(Callback::Rust(Rc::new(crate::diff_look::leave_revision))),
        ..mode_def(REVISION_MODE, diff, owner, "A commit in a git buffer.")
    })?;
    reg.mode(ModeDef {
        kind: ned_core::mode::ModeKind::Minor { global: false },
        parent: None,
        lighter: Some(Arc::from("Blob")),
        ..mode_def(BLOB_MODE, diff, owner, "A file as a revision holds it.")
    })?;
    define_rust_segment(reg, "blob", blob_segment);
    sections::define_visitor(
        reg,
        "commit",
        Rc::new(|core, b, value, how| Box::pin(visit_commit(core, b, value, how))),
    );
    let commands: [(&str, &str, AsyncRun); 2] = [
        (
            "git.show_commit",
            "Show a commit, the one at point by default.",
            |core, inv, args| Box::pin(show_commit(core, inv, args)),
        ),
        (
            "git.find_file",
            "Show a file as a revision holds it, {worktree} and {index} included. The file and revision \
             prompts default to the file, ref or commit at point.\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.",
            |core, inv, args| Box::pin(find_file(core, inv, args)),
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

pub fn is_commit(value: &SectionValue) -> bool {
    value.kind == SectionKind::Commit && value.rev.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colliding_refs_have_distinct_revision_candidates() {
        let refs = ["refs/heads/same", "refs/tags/same", "refs/heads/main"].map(|name| RefEntry {
            name: name.to_owned(),
            ..Default::default()
        });
        let rows = revisions(&refs);
        let names: Vec<&str> = rows.iter().map(|row| row.text.as_ref()).collect();
        assert_eq!(names, ["HEAD", "refs/heads/same", "refs/tags/same", "main"]);
    }

    #[test]
    fn a_patch_can_name_its_parent_before_the_headers_arrive() {
        let rev = Rev {
            rev: Arc::from("3b18e512dba79e4c8300dd08aeb37f8e728b8dad"),
            files: Arc::from([]),
        };
        let query = query_for(&rev);
        let pending = Commit::of_patch(&query, None);
        assert_eq!(
            pending.parent.as_deref(),
            Some("3b18e512dba79e4c8300dd08aeb37f8e728b8dad^")
        );
        let root = Commit::of_patch(&query, Some(&Headers::default()));
        assert_eq!(root.parent, None);
    }

    #[test]
    fn a_line_moves_by_the_lines_the_hunks_above_it_add_or_remove() {
        let diff = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n\
                    @@ -1,3 +1,4 @@\n one\n+new\n two\n three\n\
                    @@ -8,3 +9,2 @@\n eight\n-nine\n ten\n";
        assert_eq!(offset_line(diff, 1), 1, "before the change");
        assert_eq!(offset_line(diff, 2), 3, "after the added line, in its hunk");
        assert_eq!(offset_line(diff, 5), 6, "between the hunks");
        assert_eq!(offset_line(diff, 10), 10, "after the removed line, in its hunk");
        assert_eq!(offset_line(diff, 20), 20, "after both");
        assert_eq!(
            offset_line("@@ -2 +2,0 @@\n-two\n", 3),
            2,
            "a length git leaves out is 1"
        );
        assert_eq!(offset_line("", 7), 7, "no diff, no move");
        let added = "@@ -3,0 +4,2 @@\n+new\n+newer\n";
        assert_eq!(offset_line(added, 3), 3, "the line a hunk only adds after");
        assert_eq!(offset_line(added, 4), 6, "the line after the added ones");
    }

    #[test]
    fn a_listing_tells_files_submodules_and_conflicts_apart() {
        let oid = "3b18e512dba79e4c8300dd08aeb37f8e728b8dad";
        let found = |rows: &str| listed(rows.as_bytes(), &RepoPath::from("a b"));
        let file = Held::File(Arc::from(oid));
        assert_eq!(found(&format!("100644 blob {oid}\ta b\0")), file);
        assert_eq!(found(&format!("100644 {oid} 0\ta\0100755 {oid} 0\ta b\0")), file);
        for module in [
            format!("160000 commit {oid}\ta b\0"),
            format!("160000 {oid} 0\ta b\0"),
        ] {
            assert_eq!(found(&module), Held::Module, "{module}");
        }
        for none in [
            String::new(),
            format!("040000 tree {oid}\ta b\0"),
            format!("100644 blob {oid}\ta b/c\0"),
        ] {
            assert_eq!(found(&none), Held::NoFile, "{none}");
        }
        for mode in ["100644", "160000"] {
            let sides = format!("{mode} {oid} 2\ta b\0{mode} {oid} 3\ta b\0");
            assert_eq!(found(&sides), Held::Conflict, "{sides}");
        }
    }
}
