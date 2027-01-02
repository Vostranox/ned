// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Match visits to the directory entries being moved. A last-component
//! symlink keeps its own name even when its target is moved.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use ned_base::{BufferId, CancelToken};
use ned_platform::fs::{FileKind, Vfs, ssh};
use rustc_hash::{FxHashMap, FxHashSet};

use super::{recent_visit, redirect, rename_visit};
use crate::buffer::name;
use crate::command::args::cancellable;
use crate::files::{conflict::SAVING, save, sync::FileSync};
use crate::{AsyncCx, CmdError, Cx, Editor};

/// What occupies a destination. Only a move may change the spelling of its own entry.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    CaseChange,
    SameFile,
    Directories,
    Other,
}

pub fn differs_in_case(from: &Path, to: &Path) -> bool {
    from != to
        && from.parent() == to.parent()
        && from.file_name().zip(to.file_name()).is_some_and(|(a, b)| {
            a.eq_ignore_ascii_case(b)
                || a.to_str()
                    .zip(b.to_str())
                    .is_some_and(|(a, b)| a.to_lowercase() == b.to_lowercase())
        })
}

/// Look up the entries themselves. A dangling link still occupies its name, and two links to the
/// same target are separate entries.
pub async fn conflict(vfs: &dyn Vfs, from: &Path, to: &Path) -> Option<Conflict> {
    let found = vfs.lstat_many(vec![from.to_owned(), to.to_owned()]).await;
    let [source, Some(target)] = found.as_slice() else {
        return None;
    };
    let Some(source) = source else {
        return Some(Conflict::Other);
    };
    if source.stat.kind != target.stat.kind {
        return Some(Conflict::Other);
    }
    let different = if source.stat.kind == FileKind::Dir {
        Conflict::Directories
    } else {
        Conflict::Other
    };
    let mut same = match (source.stat.id, target.stat.id) {
        (Some(a), Some(b)) if a != b => return Some(different),
        (Some(_), Some(_)) => true,
        _ => false,
    };
    if differs_in_case(from, to) {
        // Two hard links can differ only in case. Where the id is missing or shared, check the
        // stored spelling. Canonicalizing a symlink would check its target instead.
        let one_entry = if same && (source.stat.kind == FileKind::Dir || source.stat.nlink == 1) {
            true
        } else if source.stat.kind == FileKind::Symlink {
            vfs.list_dir(from.parent().unwrap_or(Path::new(".")))
                .await
                .is_ok_and(|entries| {
                    let stored = |path: &Path| {
                        entries
                            .iter()
                            .any(|e| Some(e.name.as_os_str()) == path.file_name())
                    };
                    stored(from) != stored(to)
                })
        } else {
            // Neither the visit nor a typed destination has to use the stored case.
            let (a, b) = tokio::join!(vfs.canonicalize(from), vfs.canonicalize(to));
            matches!((a, b), (Ok(a), Ok(b)) if a == b)
        };
        if one_entry {
            return Some(Conflict::CaseChange);
        }
    }
    // When the listing lacks an id, only stat regular files so links stay distinct.
    if !same && source.stat.kind == FileKind::File {
        let (a, b) = tokio::join!(vfs.stat(from), vfs.stat(to));
        same = a
            .ok()
            .and_then(|s| s.id)
            .is_some_and(|id| b.is_ok_and(|s| s.id == Some(id)));
    }
    Some(if same { Conflict::SameFile } else { different })
}

/// Resolve the parent, never a final link. Folding finds candidates only:
/// two differently cased names can be separate hard links.
pub async fn same_entry(vfs: &dyn Vfs, listed: &Path, visited: &Path) -> bool {
    let (Some(a), Some(b), Some(name)) = (listed.parent(), visited.parent(), visited.file_name()) else {
        return false;
    };
    if a != b {
        if !ssh::same_host(a, b) {
            return false;
        }
        let (Ok(a), Ok(b)) = tokio::join!(vfs.canonicalize(a), vfs.canonicalize(b)) else {
            return false;
        };
        if a != b {
            return false;
        }
    }
    if listed.file_name() == Some(name) {
        return true;
    }
    let spelling = listed.with_file_name(name);
    if !differs_in_case(listed, &spelling) {
        return false;
    }
    match conflict(vfs, listed, &spelling).await {
        Some(clash) => clash == Conflict::CaseChange,
        None if vfs.lstat(listed).await.is_ok() => false,
        // Two absent names tell us nothing about case. Probe an existing entry on this volume.
        None => {
            let pair = vfs
                .list_dir(a)
                .await
                .ok()
                .and_then(|files| files.into_iter().find_map(|file| case_pair(a.join(file.name))))
                .or_else(|| case_pair(a.to_owned()));
            let Some((from, to)) = pair else { return false };
            conflict(vfs, &from, &to).await == Some(Conflict::CaseChange)
        }
    }
}

/// A stored entry and another spelling to probe its directory's case handling.
pub fn case_pair(path: PathBuf) -> Option<(PathBuf, PathBuf)> {
    let name = path.file_name()?;
    let other = [name.to_ascii_lowercase(), name.to_ascii_uppercase()]
        .into_iter()
        .find(|other| other.as_os_str() != name)?;
    let variant = path.with_file_name(other);
    Some((path, variant))
}

#[derive(Default)]
pub struct MoveVisits {
    /// Alternate spelling of an open file or one of its ancestors to the listed source.
    sources: FxHashMap<PathBuf, PathBuf>,
    /// Open sources keep their old names until the whole batch, including swaps, finishes.
    moving: FxHashSet<PathBuf>,
    /// Remember the displaced visit before its name refers to the incoming file.
    targets: FxHashMap<PathBuf, PathBuf>,
}

impl MoveVisits {
    /// Resolve source spellings before the first step of a swap can hide them.
    pub async fn new<'a>(core: &AsyncCx, sources: impl IntoIterator<Item = &'a Path>) -> Self {
        let mut by_name = FxHashMap::<String, Vec<&Path>>::default();
        for path in sources {
            if let Some(name) = path.file_name() {
                by_name
                    .entry(name.to_string_lossy().to_lowercase())
                    .or_default()
                    .push(path);
            }
        }
        let mut visits = Self::default();
        if by_name.is_empty() {
            return visits;
        }
        let candidates = core.read(|r| {
            let mut candidates = FxHashMap::default();
            for file in r.editor().buffers.iter().filter_map(|(_, b)| b.file.as_ref()) {
                for path in file.path.ancestors() {
                    if let Some(name) = path.file_name()
                        && let Some(paths) = by_name.get(&name.to_string_lossy().to_lowercase())
                    {
                        if paths.contains(&path) {
                            visits.moving.insert(path.to_owned());
                        } else {
                            candidates.insert(path.to_owned(), paths);
                        }
                    }
                }
            }
            candidates
        });
        for (path, entries) in candidates.unwrap_or_default() {
            for &entry in entries {
                if same_entry(&*core.services().vfs, entry, &path).await {
                    visits.moving.insert(entry.to_owned());
                    visits.sources.insert(path, entry.to_owned());
                    break;
                }
            }
        }
        visits
    }

    pub fn source<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        if self.sources.is_empty() {
            return Cow::Borrowed(path);
        }
        for part in path.ancestors() {
            if let Some(from) = self.sources.get(part)
                && let Ok(rest) = path.strip_prefix(part)
            {
                return Cow::Owned(if rest.as_os_str().is_empty() {
                    from.clone()
                } else {
                    from.join(rest)
                });
            }
        }
        Cow::Borrowed(path)
    }

    fn visiting(&self, ed: &Editor, entry: &Path) -> Option<BufferId> {
        ed.buffers.iter().find_map(|(id, b)| {
            let path = &b.file.as_ref()?.path;
            (self.source(path).as_ref() == entry).then_some(id)
        })
    }

    /// An absent directory entry can still name an open draft or a file removed elsewhere.
    pub async fn check_free(
        &mut self,
        core: &AsyncCx,
        from: &Path,
        to: &Path,
        cancel: &CancelToken,
    ) -> Result<(), CmdError> {
        // A swap frees the name on disk before the buffer that owns it moves.
        if self.moving.contains(to) {
            return Ok(());
        }
        let needs_check = self.moving.contains(from)
            || core.read(|r| {
                r.editor().buffers.iter().any(|(_, b)| {
                    save::save_in_progress(b) || b.file.as_ref().is_some_and(|f| f.path.starts_with(from))
                })
            })?;
        if !needs_check {
            return Ok(());
        }
        let found = cancellable(cancel, Self::new(core, [to])).await?;
        core.update(|cx| {
            let ed = cx.editor();
            let incoming: FxHashSet<_> = self.following(ed, from, to).into_iter().map(|(_, p)| p).collect();
            for (other, path) in found.following(ed, to, to) {
                ed.flush(other);
                let b = ed.buffers.get(other).ok_or(CmdError::Cancelled)?;
                if save::save_in_progress(b) {
                    return Err(CmdError::user(SAVING));
                }
                if !incoming.contains(&path) {
                    continue;
                }
                if !save::can_redirect(b, None) {
                    return Err(CmdError::UserLiteral(
                        format!("{} is in use by another buffer", name::file_name(&path)).into(),
                    ));
                }
                if let Some(file) = &b.file {
                    self.targets.insert(path, file.path.clone());
                }
            }
            Ok(())
        })?
    }

    /// Recheck both visits after overwrite confirmation and any source lookup.
    pub async fn check(
        &mut self,
        core: &AsyncCx,
        from: &Path,
        to: &Path,
        cancel: &CancelToken,
    ) -> Result<(), CmdError> {
        let mut found = cancellable(cancel, Self::new(core, [from, to])).await?;
        core.update(|cx| {
            let ed = cx.editor();
            let source = found.visiting(ed, from);
            let other = found.visiting(ed, to);
            found.sources.retain(|_, entry| entry.as_path() == from);
            self.sources.retain(|_, entry| entry.as_path() != from);
            self.sources.extend(found.sources);
            self.targets.remove(to);
            let Some(other) = other.filter(|&id| source != Some(id)) else {
                return Ok(());
            };
            ed.flush(other);
            let b = ed.buffers.get(other).ok_or(CmdError::Cancelled)?;
            if save::save_in_progress(b) {
                return Err(CmdError::user(SAVING));
            }
            // A closed source leaves the destination buffer to report a disk change.
            if source.is_some() && (b.unsaved_file() || b.open_tx().is_some_and(|tx| !tx.is_empty())) {
                return Err(CmdError::UserLiteral(
                    format!("{} is open with unsaved changes", name::file_name(to)).into(),
                ));
            }
            if let Some(file) = &b.file {
                self.targets.insert(to.to_owned(), file.path.clone());
            }
            Ok(())
        })?
    }

    fn following(&self, ed: &Editor, from: &Path, to: &Path) -> Vec<(BufferId, PathBuf)> {
        ed.buffers
            .iter()
            .filter_map(|(id, b)| {
                let path = self.source(&b.file.as_ref()?.path);
                let rest = path.strip_prefix(from).ok()?;
                Some((
                    id,
                    if rest.as_os_str().is_empty() {
                        to.to_owned()
                    } else {
                        to.join(rest)
                    },
                ))
            })
            .collect()
    }

    pub fn moved(&self, cx: &mut Cx<'_>, from: &Path, to: &Path) {
        let following = self.following(cx.editor(), from, to);
        self.moved_to(cx, following);
    }

    /// A cycle keeps every moving buffer. Redirect only a clean, idle
    /// destination that still visits the entry checked before replacement.
    pub fn moved_to(&self, cx: &mut Cx<'_>, following: Vec<(BufferId, PathBuf)>) {
        let ed = cx.editor();
        let mut moving: FxHashSet<_> = following.iter().map(|(id, _)| *id).collect();
        let mut prior = FxHashMap::default();
        let mut blocked = Vec::new();
        for (buf, path) in &following {
            let checked = self.targets.get(path);
            let Some(other) = self
                .visiting(ed, path)
                .or_else(|| checked.and_then(|old| self.visiting(ed, old)))
            else {
                continue;
            };
            if moving.contains(&other) {
                prior.insert(other, *buf);
                continue;
            }
            ed.flush(other);
            if ed.buffers.get(other).is_some_and(|b| {
                save::can_redirect(b, None)
                    || save::clean_visit(b) && b.ext.get::<FileSync>().is_some_and(|s| !s.not_on_disk())
            }) {
                redirect(ed, other, *buf);
            } else {
                blocked.push(*buf);
            }
        }
        // If B must keep its name after B -> C, A cannot claim B either.
        while let Some(id) = blocked.pop() {
            moving.remove(&id);
            if let Some(previous) = prior.remove(&id) {
                blocked.push(previous);
            }
        }
        // Snapshot visits before a swap can replace one of the old journal entries.
        let visits: Vec<_> = following.iter().map(|(buf, _)| recent_visit(cx, *buf)).collect();
        for ((buf, path), visit) in following.into_iter().zip(visits) {
            if moving.contains(&buf) {
                rename_visit(cx, buf, path, visit);
            }
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the test thread moves private file fixtures"
)]
mod tests {
    use super::super::{find_noselect, tests::with_file};
    use super::*;

    #[test]
    fn editing_the_draft_during_a_move_keeps_both_documents() {
        with_file("move-late", async |t, source, path, cancel| {
            let to = path.with_file_name("draft.txt");
            let draft = find_noselect(&t.core, &to, cancel).await.unwrap();
            t.update(|cx| cx.edit(source).unwrap().insert(0, "my ").unwrap());
            let mut visits = MoveVisits::new(&t.core, [path]).await;
            visits.check_free(&t.core, path, &to, cancel).await.unwrap();
            std::fs::rename(path, &to).unwrap();
            t.update(|cx| {
                cx.edit(draft).unwrap().insert(0, "late").unwrap();
                visits.moved(cx, path, &to);
            });
            t.read(|ed| {
                assert_eq!(ed.buffers.visiting(path), Some(source));
                assert_eq!(ed.buffers.visiting(&to), Some(draft));
                assert_eq!(
                    ed.buffers.get(source).unwrap().text(),
                    &ned_text::Text::from("my saved\n")
                );
                assert_eq!(
                    ed.buffers.get(draft).unwrap().text(),
                    &ned_text::Text::from("late")
                );
            });
        });
    }

    #[test]
    fn a_draft_under_another_spelling_of_the_parent_is_still_in_use() {
        with_file("move-alias", async |t, _, path, cancel| {
            let alias = path.with_file_name("alias");
            if !ned_platform::test_tools::symlink_or_skip(path.parent().unwrap(), &alias) {
                return;
            }
            let draft = find_noselect(&t.core, &path.with_file_name("next.txt"), cancel)
                .await
                .unwrap();
            t.update(|cx| cx.edit(draft).unwrap().insert(0, "mine").unwrap());
            let mut visits = MoveVisits::new(&t.core, [path]).await;
            assert!(
                visits
                    .check_free(&t.core, path, &alias.join("next.txt"), cancel)
                    .await
                    .is_err()
            );
            assert!(
                visits
                    .check_free(&t.core, path, &alias.join("other.txt"), cancel)
                    .await
                    .is_ok()
            );
        });
    }

    #[test]
    fn a_directory_carries_its_open_descendants() {
        with_file("move-child", async |t, _, path, cancel| {
            let old = path.with_file_name("old");
            let new = path.with_file_name("new");
            std::fs::create_dir(&old).unwrap();
            std::fs::create_dir(&new).unwrap();
            std::fs::write(old.join("x"), "disk").unwrap();
            find_noselect(&t.core, &old.join("x"), cancel).await.unwrap();
            let draft = find_noselect(&t.core, &new.join("x"), cancel).await.unwrap();
            t.update(|cx| cx.edit(draft).unwrap().insert(0, "mine").unwrap());
            std::fs::remove_dir(&new).unwrap();
            let mut visits = MoveVisits::new(&t.core, [old.as_path()]).await;
            assert!(visits.check_free(&t.core, &old, &new, cancel).await.is_err());
        });
    }

    #[test]
    fn a_closed_backup_can_restore_a_deleted_file_except_during_a_save() {
        with_file("move-backup", async |t, _, path, cancel| {
            let to = path.with_file_name("empty");
            std::fs::write(&to, "").unwrap();
            let dest = find_noselect(&t.core, &to, cancel).await.unwrap();
            let backup = path.with_file_name("backup");
            std::fs::write(&backup, "restored").unwrap();
            std::fs::remove_file(&to).unwrap();
            let mut visits = MoveVisits::new(&t.core, [backup.as_path()]).await;
            let saving = save::save_turn(&t.core, dest, cancel).await.unwrap();
            assert!(visits.check_free(&t.core, &backup, &to, cancel).await.is_err());
            drop(saving);
            visits.check_free(&t.core, &backup, &to, cancel).await.unwrap();
            std::fs::rename(&backup, &to).unwrap();
            t.update(|cx| visits.moved(cx, &backup, &to));
            t.read(|ed| assert_eq!(ed.buffers.visiting(&to), Some(dest)));
            assert_eq!(std::fs::read_to_string(&to).unwrap(), "restored");
        });
    }
}
