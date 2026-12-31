// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken};
use ned_core::compare::{self, base::Base};
use ned_core::files::encoding::FileForm;
use ned_core::{AsyncCx, CmdError, Cx, Editor, TaskHandle, TaskScope};
use ned_git::RepoHandle;
use ned_git::blobs::BlobCache;
use ned_git::parse::quoted_path::RepoPath;
use ned_platform::fs::{FileKind, ssh};
use ned_text::Text;
use rustc_hash::FxHashMap;
use tokio_util::bytes::Bytes;

use crate::revision::{self, BlobRead, FileVersion, Purpose, VisitOrder};
use crate::stash_cleanup::parents;
use crate::{diff_buffer, sections};

#[derive(Clone, Debug)]
pub(crate) struct Side {
    pub buffer: BufferId,
    pub created: bool,
    follow: Option<Rc<Follow>>,
}

impl Side {
    pub(super) fn new(buffer: BufferId, created: bool) -> Self {
        Self {
            buffer,
            created,
            follow: None,
        }
    }

    /// A buffer may pass to another comparison. Only the request that opened this pair follows Git.
    pub(super) fn opened(&self, ed: &mut Editor, comparison: u64) {
        if let Some(source) = &self.follow
            && let Some(buffer) = ed.buffers.get_mut(self.buffer)
        {
            buffer.ext.insert(Following(comparison, Rc::clone(source)));
        }
    }
}

#[derive(Default)]
struct Blobs(FxHashMap<PathBuf, BlobCache>);

/// Hold the shared reader until both sides are ready, then release it so `git cat-file` can exit.
fn blobs_of(ed: &mut Editor, repo: &RepoHandle) -> BlobCache {
    ed.ext
        .get_or_default::<Blobs>()
        .0
        .entry(repo.paths().worktree.clone())
        .or_insert_with(|| BlobCache::shared(repo))
        .clone()
}

pub(super) fn release_blobs(ed: &mut Editor) {
    ed.ext.remove::<Blobs>();
}

/// Only an explicit visit waits for the user to quit. A refresh uses the shared reader's timeout.
fn reader_of(
    core: &AsyncCx,
    repo: &RepoHandle,
    order: VisitOrder,
) -> Result<(BlobCache, CancelToken), CmdError> {
    Ok(match order {
        VisitOrder::Open(_) => (
            core.update(|cx| blobs_of(cx.editor(), repo))?.interactive(),
            CancelToken::quit_scoped(&core.services().interrupt.quit),
        ),
        VisitOrder::Refresh { .. } => (BlobCache::shared(repo), CancelToken::detached()),
    })
}

/// A missing file is empty. The flag tells whether `order` owns the buffer.
pub(super) async fn show_side(
    core: &AsyncCx,
    order: VisitOrder,
    version: FileVersion<'_>,
    blobs: &BlobCache,
    quit: &CancelToken,
) -> Result<(BufferId, bool), CmdError> {
    loop {
        let side = Box::pin(prepare_side(core, order, version, blobs, quit)).await?;
        if let Some(shown) = side.try_install(core, quit)? {
            return Ok(shown);
        }
    }
}

async fn prepare_side(
    core: &AsyncCx,
    order: VisitOrder,
    version: FileVersion<'_>,
    blobs: &BlobCache,
    quit: &CancelToken,
) -> Result<revision::PreparedVersion, CmdError> {
    let FileVersion { repo, path, rev, .. } = version;
    let file = readable(repo, path)?;
    let version = FileVersion {
        reader: Some((blobs, &file)),
        ..version
    };
    let show = revision::prepare_version(core, order, version, quit, async || {
        let oid = version.id_now(quit).await?;
        let bytes = match &oid {
            Some(oid) => blobs
                .checked_out(oid, &file, quit.clone())
                .await
                .map_err(|err| revision::read_error(err, rev, path))?
                .unwrap_or_default(),
            None => Bytes::new(),
        };
        let lasting = revision::is_full_oid(rev);
        Ok(Some(BlobRead { oid, bytes, lasting }))
    });
    // Keep the nested Git read and decode futures out of the layout of each comparison task.
    Box::pin(show).await?.ok_or(CmdError::Cancelled)
}

/// A lossy conversion of a remote name could read a different file.
pub(super) fn readable(repo: &RepoHandle, path: &RepoPath) -> Result<PathBuf, CmdError> {
    let root = &repo.paths().worktree;
    if ssh::is_remote(root) {
        ssh::RemoteName::operand(&path.under(root)).map_err(|err| CmdError::user(err.to_string()))?;
    }
    Ok(path.relative_in(root))
}

/// A visit follows a link. Git stores only the link text.
fn is_link(path: &RepoPath) -> CmdError {
    CmdError::UserLiteral(format!("{} is a symbolic link", path.heading()).into())
}

pub(super) fn refuse_link(path: &RepoPath, mode: u32) -> Result<(), CmdError> {
    if mode == 0o120000 {
        Err(is_link(path))
    } else {
        Ok(())
    }
}

pub(super) fn blob_side(
    core: &AsyncCx,
    order: VisitOrder,
    repo: &RepoHandle,
    rev: &str,
    path: &RepoPath,
    encoding: FileForm,
) -> impl Future<Output = Result<Side, CmdError>> {
    named_blob_side(core, order, repo, rev, rev, path, encoding)
}

/// Keep the requested name when the file picker has already resolved the revision.
pub(super) async fn named_blob_side(
    core: &AsyncCx,
    order: VisitOrder,
    repo: &RepoHandle,
    name: &str,
    rev: &str,
    path: &RepoPath,
    encoding: FileForm,
) -> Result<Side, CmdError> {
    let version = FileVersion {
        repo,
        path,
        name,
        key: name,
        rev,
        purpose: Purpose::Compare(encoding),
        reader: None,
    };
    let (blobs, quit) = reader_of(core, repo, order)?;
    let (buffer, created) = show_side(core, order, version, &blobs, &quit).await?;
    Ok(Side::new(buffer, created))
}

/// The destination stays fixed. A commit or an index update can change its source name.
#[derive(Debug)]
struct Follow {
    repo: RepoHandle,
    path: RepoPath,
    form: FileForm,
    rev: Arc<str>,
    staged: bool,
}

struct Following(u64, Rc<Follow>);

pub(super) async fn staged_sides(
    core: &AsyncCx,
    order: VisitOrder,
    repo: &RepoHandle,
    head_path: &RepoPath,
    path: &RepoPath,
) -> Result<(Side, Side, Base), CmdError> {
    let form = encoding_at(core, repo, path)?;
    let mut head = blob_side(core, order, repo, "HEAD", head_path, form).await?;
    let index = blob_side(core, order, repo, revision::INDEX, path, form).await?;
    head.follow = Some(Rc::new(Follow {
        repo: repo.clone(),
        path: path.clone(),
        form,
        rev: Arc::from("HEAD"),
        staged: true,
    }));
    let base = Base::Buffer(head.buffer);
    Ok((head, index, base))
}

impl Follow {
    async fn refresh(
        &self,
        core: &AsyncCx,
        comparison: u64,
        old: BufferId,
        new: BufferId,
    ) -> Result<(), CmdError> {
        let quit = CancelToken::detached();
        let repo = &self.repo;
        let path = &self.path;
        let blobs = BlobCache::shared(repo);
        // A path already in the old tree cannot be a rename destination.
        let orig = if blobs
            .entry(&self.rev, &readable(repo, path)?, quit.clone())
            .await
            .map_err(sections::git_error)?
            .is_some()
        {
            None
        } else if self.staged {
            diff_buffer::rename_from(repo, path, &["--cached"], &quit).await?
        } else {
            diff_buffer::rename_from(repo, path, &["--end-of-options", &self.rev], &quit).await?
        };
        let prepare = async |side, path: &RepoPath, rev: &str| {
            let order = VisitOrder::Refresh { comparison, side };
            let version = FileVersion {
                repo,
                path,
                name: rev,
                key: rev,
                rev,
                purpose: Purpose::Compare(self.form),
                reader: None,
            };
            prepare_side(core, order, version, &blobs, &quit).await
        };
        let before = prepare(old, orig.as_ref().unwrap_or(path), &self.rev);
        let (before, after) = if self.staged {
            let index = prepare(new, path, revision::INDEX);
            let (head, index) = futures_util::future::try_join(before, index).await?;
            (head, Some(index))
        } else {
            (before.await?, None)
        };
        core.update(|cx| {
            let ed = cx.editor();
            if !before.current(ed)? {
                return Ok(());
            }
            if let Some(index) = &after {
                if !index.current(ed)? {
                    return Ok(());
                }
            } else if ed.buffers.visiting(&path.under(&repo.paths().worktree)) != Some(new) {
                return Ok(());
            }
            before.install(cx)?;
            if let Some(index) = after {
                index.install(cx)?;
            }
            Ok(())
        })?
    }
}

/// A newer read of this pair or closing its blob buffer stops the old read.
struct PairRead(TaskHandle);

impl Drop for PairRead {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Either pane can hold the revision after a swap.
pub(crate) fn refresh_pairs(cx: &mut Cx<'_>, affected: impl Fn(&RepoHandle, &Path, &Base) -> bool) {
    let ed = cx.editor();
    let mut reads = Vec::new();
    for c in compare::session::all(ed) {
        for (old, new) in [(c.a, c.b), (c.b, c.a)] {
            let Some(Following(id, source)) = ed.buffers.get(old).and_then(|b| b.ext.get::<Following>())
            else {
                continue;
            };
            if *id != c.id {
                continue;
            }
            let repo = &source.repo;
            let path = source.path.under(&repo.paths().worktree);
            if affected(repo, &path, &Base::Revision(Arc::clone(&source.rev)))
                || affected(repo, &path, &Base::Index)
                || revision::blob_source(ed, old).is_some_and(|(file, _)| affected(repo, &file, &Base::Index))
            {
                reads.push((c.id, old, new, Rc::clone(source)));
            }
        }
    }
    for (comparison, old, new, source) in reads {
        let task = cx.spawn(TaskScope::Detached, "git-compare-refresh", move |core| {
            Box::pin(async move {
                let _ = source.refresh(&core, comparison, old, new).await;
            })
        });
        if let Some(buffer) = cx.editor().buffers.get_mut(old) {
            buffer.ext.insert(PairRead(task));
        }
    }
}

pub(super) fn encoding_of(core: &AsyncCx, b: Option<BufferId>) -> Result<FileForm, CmdError> {
    Ok(core.read(|r| {
        b.and_then(|b| r.editor().buffers.get(b))
            .map_or_else(FileForm::default, |buffer| buffer.form())
    })?)
}

pub(super) fn encoding_at(core: &AsyncCx, repo: &RepoHandle, path: &RepoPath) -> Result<FileForm, CmdError> {
    let file = path.under(&repo.paths().worktree);
    encoding_of(core, core.read(|r| r.editor().buffers.visiting(&file))?)
}

/// Open the work tree file first so its buffer determines the blob's encoding.
pub(super) async fn beside_file(
    core: &AsyncCx,
    order: VisitOrder,
    repo: &RepoHandle,
    rev: &str,
    path: &RepoPath,
) -> Result<(Side, Side), CmdError> {
    beside_path(core, order, repo, rev, path, path).await
}

pub(super) async fn beside_path(
    core: &AsyncCx,
    order: VisitOrder,
    repo: &RepoHandle,
    rev: &str,
    old: &RepoPath,
    path: &RepoPath,
) -> Result<(Side, Side), CmdError> {
    let object = if rev == revision::INDEX { ":" } else { rev };
    let (blobs, quit) = reader_of(core, repo, order)?;
    if let Some(entry) = blobs
        .entry(object, &readable(repo, old)?, quit)
        .await
        .map_err(sections::git_error)?
    {
        refuse_link(old, entry.mode)?;
    }
    let file = file_side(core, repo, path).await?;
    let encoding = encoding_of(core, Some(file.buffer))?;
    let mut version = blob_side(core, order, repo, rev, old, encoding).await?;
    if old != path {
        if core.read(|r| r.editor().buffers.visiting(&path.under(&repo.paths().worktree)))?
            != Some(file.buffer)
        {
            return Err(CmdError::Cancelled);
        }
        version.follow = Some(Rc::new(Follow {
            repo: repo.clone(),
            path: path.clone(),
            form: encoding,
            rev: Arc::from(rev),
            staged: false,
        }));
    }
    Ok((version, file))
}

pub(super) fn private_side(
    cx: &mut Cx<'_>,
    order: VisitOrder,
    repo: &RepoHandle,
    rev: &str,
    path: &RepoPath,
    text: Text,
) -> Result<Side, CmdError> {
    order.check(cx.editor())?;
    let buffer = revision::private_blob_buffer(cx, &repo.paths().worktree, path, rev, text)?;
    order.claim(cx.editor(), buffer);
    Ok(Side::new(buffer, true))
}

/// No revision exists before the first commit, so this side has no blob commands.
pub(super) fn empty_side(
    cx: &mut Cx<'_>,
    order: VisitOrder,
    repo: &RepoHandle,
    path: &RepoPath,
) -> Result<Side, CmdError> {
    order.check(cx.editor())?;
    let file = path.under(&repo.paths().worktree);
    let label = Base::Revision("empty".into());
    let buffer = compare::base::git_buffer(cx, &file, &label, Default::default())?;
    order.claim(cx.editor(), buffer);
    Ok(Side::new(buffer, true))
}

/// A symlink in a parent directory could redirect the visit outside the worktree.
pub(super) async fn file_side(core: &AsyncCx, repo: &RepoHandle, path: &RepoPath) -> Result<Side, CmdError> {
    let file = path.under(&repo.paths().worktree);
    let paths = parents(path).chain([path.clone()]).collect();
    let stats = crate::safety::stamps(&*core.services().vfs, repo, paths).await?;
    for (entry, stat) in stats {
        if let Some(stat) = stat {
            if stat.kind == FileKind::Symlink {
                return Err(is_link(&entry));
            }
            if &entry == path && stat.kind != FileKind::File {
                return Err(CmdError::UserLiteral(
                    format!("{} is not a regular file", path.heading()).into(),
                ));
            }
        }
    }
    let buffer = ned_core::files::visit::find_noselect(core, &file, &CancelToken::detached()).await?;
    Ok(Side::new(buffer, false))
}

pub(super) fn buffer_side(ed: &Editor, b: BufferId) -> Result<Side, CmdError> {
    if ed.buffers.get(b).is_none() {
        return Err(CmdError::user("No such buffer"));
    }
    Ok(Side::new(b, false))
}
