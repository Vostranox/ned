// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git operands in the invoking window. Looking up a row in the applied document preserves its identity
//! while a refresh is in flight and the row is still visible.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{BufferId, Pos, ViewId};
use ned_core::buffer::Buffer;
use ned_core::list::index::{FileRef, Target};
use ned_core::section::SectionState;
use ned_core::{AsyncCx, CmdError, Editor, Invocation};
use ned_git::parse::quoted_path::RepoPath;

use crate::sections::{self, Faces, What};
use crate::status::RefKind;
use crate::{blame, branch, revision, stash};

#[derive(Default)]
pub(crate) struct AtPoint {
    pub file: Option<PathBuf>,
    pub commit: Option<Arc<str>>,
    pub reference: Option<(RefKind, Arc<str>)>,
    pub stash: Option<ned_git::parse::log::StashEntry>,
    pub autostash: Option<Arc<str>>,
    pub module: Option<Arc<str>>,
    pub directory: Option<PathBuf>,
    remote: Option<Arc<str>>,
}

impl AtPoint {
    pub fn read(core: &AsyncCx, inv: &Invocation) -> Result<Self, CmdError> {
        Ok(core.update(|cx| Self::in_view(cx.editor(), inv.buffer, inv.view))?)
    }

    /// A single selected stash takes precedence over the row just past its newline.
    pub fn read_stash(core: &AsyncCx, inv: &Invocation) -> Result<Self, CmdError> {
        Ok(core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let Some(view) = ed.views.get(inv.view).filter(|v| v.buffer == inv.buffer) else {
                return Self::default();
            };
            let sel = view.sels.primary();
            let mut at = sel.head;
            if let Some(region) = ned_core::select::active_region(&view.sels, sel)
                && let Some(buffer) = ed.buffers.get(inv.buffer)
                && let Some(key) = crate::selection::single_heading(buffer, &region)
                && matches!(buffer.items.get(key).and_then(What::of), Some(What::Stash(_)))
            {
                at = region.start;
            }
            Self::of(ed, inv.buffer, at)
        })?)
    }

    pub fn in_view(ed: &mut Editor, buffer: BufferId, view: ViewId) -> Self {
        ed.flush(buffer);
        let Some(view) = ed.views.get(view).filter(|v| v.buffer == buffer) else {
            return Self::default();
        };
        Self::of(ed, buffer, view.sels.primary().head)
    }

    fn of(ed: &Editor, b: BufferId, pos: Pos) -> Self {
        let Some(buffer) = ed.buffers.get(b) else {
            return Self::default();
        };
        let key = buffer.items.at(pos);
        let (blob_file, blob_rev) = revision::blob_at_point(buffer).unzip();
        let target = key.and_then(|k| buffer.items.get(k)?.target.as_ref());
        let mut point = Self {
            directory: match target {
                Some(Target::Dir(path)) => Some(path.clone()),
                _ => None,
            },
            file: match target {
                Some(Target::Location {
                    file: FileRef::Path(path),
                    ..
                }) if buffer.props.kind.as_ref() == ned_core::buffer::kind::DIR_LISTING => Some(path.clone()),
                _ => blob_file.or_else(|| buffer.file.as_ref().map(|f| f.path.clone())),
            },
            commit: crate::rebase::todo_commit_at(ed, buffer, pos)
                .or_else(|| blame::commit_of_line(ed, b, pos))
                .or_else(|| {
                    blob_rev.filter(|rev| !matches!(rev.as_ref(), revision::INDEX | revision::WORKTREE))
                }),
            ..Self::default()
        };
        let Some(git) = sections::ui_buffer(ed, b) else {
            return point;
        };
        let top = &git.repo().paths().worktree;
        let Some(state) = buffer.ext.get::<SectionState>() else {
            return point;
        };
        match git.view().mode() {
            revision::REVISION_MODE => point.commit = revision::Commit::shown(ed, b).map(|c| c.oid),
            stash::STASH_MODE => point.stash = stash::detail(ed, b),
            _ => {}
        }
        let mut next = crate::selection::section_item_at(buffer, state, pos);
        while let Some(key) = next {
            let Some(item) = buffer.items.get(key) else { break };
            next = item.parent;
            let Some(node) = state.node_of(key).and_then(|n| state.table().get(n)) else {
                continue;
            };
            match &*node.ty {
                "file" | "hunk" | "stat-file" if point.file.is_none() => {
                    let path =
                        sections::section_path(ed, b, pos, key).map(|path| sections::file_in(top, &path));
                    if matches!(What::of(item), Some(What::Untracked(path)) if path.as_bytes().ends_with(b"/"))
                    {
                        point.directory = path;
                    } else {
                        point.file = path;
                    }
                }
                "commit" => {
                    point.reference = ref_label(ed, buffer, pos).or_else(|| named_ref(&node.value));
                    if let Some(What::Commit(commit)) = What::of(item) {
                        point.commit = Some(Arc::clone(commit));
                    }
                }
                "headers" => {
                    point.reference = ref_label(ed, buffer, pos);
                    if git.view().mode() == revision::REVISION_MODE
                        && buffer.text().line_of(pos) != buffer.text().line_of(node.heading.start)
                        && let Some(commit) = sections::commit_at(ed, b, pos)
                    {
                        point.commit = Some(Arc::from(commit));
                    }
                }
                "module" => point.module = Some(Arc::clone(&node.value)),
                "stash" if node.value.as_ref() == "autostash" => {
                    if let Some(What::Stash(oid)) = What::of(item) {
                        point.autostash = Some(Arc::clone(oid));
                    }
                }
                "stash" if point.stash.is_none() => {
                    point.stash = sections::SectionData::of(ed, b, item)
                        .and_then(|data| stash::from_snapshot(&data).cloned());
                }
                "remote" => point.remote = node.value.strip_prefix("Remote ").map(Arc::from),
                _ => {}
            }
        }
        point
    }

    pub fn revision(&self) -> Option<&str> {
        self.reference
            .as_ref()
            .map(|(_, name)| name.as_ref())
            .or(self.commit.as_deref())
            .or_else(|| self.stash.as_ref().map(|entry| entry.selector.as_str()))
    }

    /// A short ref can be ambiguous or look like an option.
    pub fn revision_in<'a>(&self, names: impl Iterator<Item = &'a str>) -> Option<std::borrow::Cow<'_, str>> {
        let rev = self.revision()?;
        let ambiguous = rev.starts_with('-') || names.filter(|name| *name == rev).nth(1).is_some();
        if self.reference.is_some() && ambiguous {
            return self.full_ref().map(Into::into);
        }
        Some(rev.into())
    }

    pub fn full_ref(&self) -> Option<String> {
        let (kind, name) = self.reference.as_ref()?;
        let prefix = match kind {
            RefKind::Local | RefKind::Head => "heads",
            RefKind::Remote => "remotes",
            RefKind::Tag => "tags",
        };
        Some(format!("refs/{prefix}/{name}"))
    }

    pub fn remote<'a>(&'a self, remotes: &'a [String]) -> Option<&'a str> {
        if let Some((RefKind::Remote, name)) = &self.reference {
            return branch::split_remote_branch(name, remotes).map(|(remote, _)| remote);
        }
        self.remote
            .as_deref()
            .filter(|name| remotes.iter().any(|r| r == name))
    }

    /// The decorated ref as named on the chosen remote, without its local tracking prefix.
    pub fn remote_ref(&self, remotes: &[String], chosen: &str) -> Option<(RefKind, &str)> {
        let (kind, name) = self.reference.as_ref()?;
        let name = if *kind == RefKind::Remote {
            let (remote, branch) = branch::split_remote_branch(name, remotes)?;
            (remote == chosen).then_some(branch)?
        } else {
            name.as_ref()
        };
        Some((*kind, name))
    }

    pub fn relative_file(&self, top: &Path) -> Option<RepoPath> {
        relative_path(self.file.as_ref()?, top)
    }
}

/// For WSL visits, compare paths as the Git job sees them.
pub(crate) fn relative_path(file: &Path, top: &Path) -> Option<RepoPath> {
    let path = ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Git, file);
    let relative = ned_platform::path::below(&path, top)?;
    ned_git::blobs::repo_path(&relative).ok()
}

fn named_ref(full: &str) -> Option<(RefKind, Arc<str>)> {
    [
        ("refs/heads/", RefKind::Local),
        ("refs/remotes/", RefKind::Remote),
        ("refs/tags/", RefKind::Tag),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| full.strip_prefix(prefix).map(|name| (kind, Arc::from(name))))
}

/// Read just the named ref span. The same words can occur in a commit subject,
/// and a single commit can have several independently selectable decorations.
fn ref_label(ed: &Editor, buffer: &Buffer, pos: Pos) -> Option<(RefKind, Arc<str>)> {
    let faces = Faces::of(ed)?;
    let (range, props) = buffer
        .spans()
        .runs(pos..pos)
        .next()
        .filter(|(r, _)| r.contains(&pos))?;
    if let Some(reference) = props.field.as_deref().and_then(named_ref) {
        return Some(reference);
    }
    let face = props.face?;
    let kind = if face == faces.tag {
        RefKind::Tag
    } else if face == faces.branch_remote {
        RefKind::Remote
    } else if face == faces.branch_local {
        RefKind::Local
    } else {
        return None;
    };
    let line = buffer.text().line_range(buffer.text().line_of(pos));
    if range.start > line.start
        && buffer
            .text()
            .slice(line.start..range.start)
            .to_cow()
            .ends_with(" (")
    {
        return None;
    }
    let text = buffer.text().slice(range.clone()).to_cow();
    let name = text.trim();
    let start = range.start + text.len() - text.trim_start().len();
    (start..start + name.len())
        .contains(&pos)
        .then(|| (kind, Arc::from(name)))
}
