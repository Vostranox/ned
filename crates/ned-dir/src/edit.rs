// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Resolve overwrite questions before writing. Retarget links last so edits below a link reach its old target.

pub use ned_platform::fs::vfs::parse_permissions;
use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken};
use ned_core::command::{ArgSpec, ArgValue};
use ned_core::cx::ReadCx;
use ned_core::files::visit::moves::MoveVisits;
use ned_core::keymap::map;
use ned_core::list::{CommitReport, EditPolicy, EditTarget, FieldEdit, FieldInput, FieldSpec, grammar};
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError};
use ned_platform::fs::{EntryId, REPLACED, Vfs};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::buffer::{self, Spot, entries, expand, refresh_dirs};
use crate::listing::Entry;
use crate::marks::FLAGGED;
use crate::ops::{self, Conflict};

pub const EDIT_MAP: &str = "dir-edit";

const DUPLICATE_NAME: &str = "Trying to rename 2 files to the same name";

/// Toggling `-` restores the first character listed for that position.
static PERMISSION_PLACES: LazyLock<Arc<[Arc<str>]>> = LazyLock::new(|| {
    ["r-", "w-", "xsS-", "r-", "w-", "xsS-", "r-", "w-", "xtT-"]
        .into_iter()
        .map(Arc::from)
        .collect()
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKind {
    Name,
    Link,
    Permissions,
}

enum Attribute {
    Flag,
    Link(String),
    Mode(u32),
}

#[derive(Clone, Debug)]
struct Field {
    kind: FieldKind,
    entry: Arc<Entry>,
    buf: BufferId,
    /// Resolve relative to the directory the listing uses for this name.
    base: PathBuf,
}

#[derive(Default)]
pub(crate) struct NameEdit {
    fields: RefCell<Vec<Field>>,
}

impl EditTarget for NameEdit {
    fn fields(&self, cx: &ReadCx<'_>, buf: BufferId) -> Vec<FieldSpec> {
        let ed = cx.editor();
        let list_root = buffer::state(ed, buf)
            .filter(|d| !d.is_dir_listing())
            .map(|d| d.root.clone());
        let mut specs = Vec::new();
        let mut fields = Vec::new();
        for (item, range, tag) in entries(ed, buf) {
            if tag.entry.is_dots() {
                continue;
            }
            let base = match &list_root {
                Some(root) if tag.entry.depth == 0 => root.clone(),
                _ => tag.entry.path.parent().unwrap_or(Path::new("/")).to_path_buf(),
            };
            // `chmod` on a link would change its target.
            let perms = tag.perms.clone().filter(|_| !tag.entry.is_link());
            let parts = [
                Some((FieldKind::Name, tag.name.clone())),
                tag.link.clone().map(|r| (FieldKind::Link, r)),
                perms.map(|r| (FieldKind::Permissions, r)),
            ];
            for (kind, part) in parts.into_iter().flatten() {
                let input = match kind {
                    FieldKind::Permissions => FieldInput::Overwrite(Arc::clone(&PERMISSION_PLACES)),
                    FieldKind::Name | FieldKind::Link => FieldInput::Insert,
                };
                specs.push(FieldSpec {
                    range: range.start + part.start..range.start + part.end,
                    item: Some(item),
                    input,
                });
                fields.push(Field {
                    kind,
                    entry: Arc::clone(&tag.entry),
                    buf,
                    base: base.clone(),
                });
            }
        }
        *self.fields.borrow_mut() = fields;
        specs
    }

    fn policy(&self) -> EditPolicy {
        EditPolicy::OnCommit
    }

    fn single_line(&self) -> bool {
        true
    }

    fn commit(&self, cx: AsyncCx, edits: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport> {
        let fields = self.fields.borrow().clone();
        Box::pin(commit(cx, fields, edits))
    }

    fn keymap(&self) -> Option<&str> {
        Some(EDIT_MAP)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rename {
    /// Index in the edit session or operation queue.
    pub(crate) field: usize,
    pub(crate) entry: Arc<Entry>,
    pub(crate) from: PathBuf,
    pub(crate) to: PathBuf,
    /// The source or first destination that names the same entry as `to`.
    place: PathBuf,
    approval: Option<ops::Approval>,
}

impl Rename {
    pub(crate) fn new(field: usize, entry: Arc<Entry>, to: PathBuf) -> Rename {
        Rename {
            field,
            from: entry.path.clone(),
            entry,
            place: to.clone(),
            approval: None,
            to,
        }
    }
}

/// The listing shows each control character as '?'. Keep literal question
/// marks in the same sequence, or let the user remove all placeholders.
fn actual_name(old: &str, new: &str) -> Option<String> {
    if !new.contains('?') || !old.chars().any(char::is_control) {
        return Some(new.to_owned());
    }
    let mut originals = old
        .chars()
        .filter(|&c| ned_platform::path::listing_char(c) == '?');
    let mut name = String::with_capacity(new.len());
    for ch in new.chars() {
        name.push(if ch == '?' { originals.next()? } else { ch });
    }
    originals.next().is_none().then_some(name)
}

async fn commit(core: AsyncCx, fields: Vec<Field>, edits: Vec<FieldEdit>) -> CommitReport {
    let vfs = core.services().vfs.clone();
    let mut report = CommitReport::default();
    let cancel = CancelToken::detached();
    let Ok(_writing) = core.update(|cx| ops::track(cx.editor(), "Directory edit".into(), &cancel)) else {
        return report;
    };
    let mut renames = Vec::new();
    let mut attributes = Vec::new();
    let mut dirs = Vec::new();
    for edit in &edits {
        if cancel.is_cancelled() {
            return report;
        }
        let Some(field) = fields.get(edit.field) else {
            continue;
        };
        if let Some(dir) = field.entry.path.parent() {
            dirs.push(dir.to_path_buf());
        }
        // A writable transaction can bypass the session's guards.
        if field.kind != FieldKind::Permissions && edit.new.contains(['\n', '\r']) {
            record(
                &mut report,
                edit.field,
                Err(format!("A line break in {:?}", &*edit.new)),
            );
            continue;
        }
        let applied = match field.kind {
            FieldKind::Name if edit.new.is_empty() => {
                attributes.push((edit.field, Attribute::Flag));
                continue;
            }
            FieldKind::Name | FieldKind::Link => {
                let link = field.kind == FieldKind::Link;
                let old = if link {
                    field.entry.ls.link.as_deref().unwrap_or_default()
                } else {
                    &field.entry.ls.name
                };
                let lossy = if link {
                    old.contains(char::REPLACEMENT_CHARACTER)
                        && vfs
                            .lstat_many(vec![field.entry.path.clone()])
                            .await
                            .into_iter()
                            .next()
                            .flatten()
                            .and_then(|e| e.link_target)
                            .is_none_or(|p| p.to_str().is_none())
                } else {
                    field
                        .entry
                        .path
                        .file_name()
                        .is_some_and(|name| name.to_str().is_none())
                };
                let Some(name) = actual_name(old, &edit.new)
                    .filter(|s| !lossy || !s.contains(char::REPLACEMENT_CHARACTER))
                else {
                    let why = core
                        .read(|r| {
                            ned_core::keymap::describe::substitute_keys(
                                r.editor(),
                                field.buf,
                                r"its special characters cannot be edited here; use \<dir>\[dir.rename]",
                            )
                            .into_owned()
                        })
                        .unwrap_or_else(|err| err.to_string());
                    record(&mut report, edit.field, Err(why));
                    continue;
                };
                if link {
                    attributes.push((edit.field, Attribute::Link(name)));
                    continue;
                }
                if !field.entry.is_dir
                    && ned_platform::path::Style::HOST.ends_with_separator(Path::new(&name))
                {
                    let why = io::ErrorKind::NotADirectory.to_string();
                    record(&mut report, edit.field, Err(why));
                    continue;
                }
                let to = expand(&field.base, &name);
                if let Some(parent) = to.parent() {
                    dirs.push(parent.to_path_buf());
                }
                renames.push(Rename::new(edit.field, Arc::clone(&field.entry), to));
                continue;
            }
            FieldKind::Permissions => match parse_permissions(&edit.new) {
                Some(mode) => {
                    attributes.push((edit.field, Attribute::Mode(mode)));
                    continue;
                }
                None => Err(format!("Invalid permissions: {}", edit.new)),
            },
        };
        record(&mut report, edit.field, applied);
    }
    let mut visits = MoveVisits::new(&core, renames.iter().map(|r| r.from.as_path())).await;
    let Renamed {
        steps,
        copies,
        circular,
        stopped,
    } = rename_all(&core, &*vfs, renames, &mut visits, &mut report, &cancel).await;
    let moves = buffer::MoveIndex::new(&steps);
    let rejected: FxHashSet<_> = report
        .rejected
        .iter()
        .map(|(id, _)| &fields[*id])
        .filter(|f| f.kind == FieldKind::Name)
        .map(|f| &f.entry.path)
        .collect();
    // Finish descendants before changing a directory's mode or retargeting a parent link.
    attributes.sort_by_key(|(i, _)| std::cmp::Reverse(fields[*i].entry.depth));
    let mut relinked = Vec::new();
    let mut flags = Vec::new();
    for (field, change) in attributes {
        let listed = &fields[field].entry;
        // Cancellation can arrive while a swap is finishing. Still replay its moves
        // below so visits and deletion marks follow the files that actually moved.
        if stopped || cancel.is_cancelled() || rejected.contains(&listed.path) {
            record(&mut report, field, Err(CmdError::Cancelled.to_string()));
            continue;
        }
        let Some(path) = buffer::surviving(&listed.path, &moves) else {
            record(&mut report, field, Err(REPLACED.to_owned()));
            continue;
        };
        let entry = copies.get(&listed.path).unwrap_or(listed);
        let result = match change {
            Attribute::Link(target) => relink(&*vfs, &path, entry, &target, &cancel)
                .await
                .map(|()| relinked.push(path)),
            Attribute::Mode(mode) => change_mode(&*vfs, &path, entry, mode, &cancel).await,
            Attribute::Flag => {
                if let Err(err) = entry.check_at(&*vfs, &path).await {
                    record(&mut report, field, Err(err.to_string()));
                    continue;
                }
                // A file list can use an absolute key outside the listing root.
                let key = (path == listed.path).then(|| Arc::clone(&listed.key));
                flags.push((field, fields[field].buf, path, key));
                continue;
            }
        };
        record(&mut report, field, result);
    }
    let _ = core.update(|cx| {
        let ed = cx.editor();
        if let Some(buf) = fields.first().map(|f| f.buf) {
            ed.flush(buf);
            keep_point(ed, buf, &moves);
        }
        if circular {
            ed.message("Circular renaming: using temporary file name");
        }
        relinked.extend(buffer::follow_moves(cx, &moves, &visits));
        let mut gone: Vec<PathBuf> = steps
            .iter()
            .flat_map(|(from, to)| [from.clone(), to.clone()])
            .collect();
        let relinked = buffer::follow_links(cx, relinked, &gone);
        for (field, buf, path, key) in flags {
            // A deletion flag below a retargeted link could delete a different file.
            let elsewhere = path
                .ancestors()
                .skip(1)
                .any(|dir| relinked.iter().any(|link| link == dir));
            let result = if !elsewhere
                && let Some(d) = buffer::state_mut(cx.editor(), buf)
                && let Some(key) = key.or_else(|| buffer::key_in(d, &path).map(Arc::from))
            {
                d.set_mark(&key, Some(FLAGGED));
                Ok(())
            } else {
                Err(REPLACED.to_owned())
            };
            record(&mut report, field, result);
        }
        gone.extend(relinked);
        dirs.extend(gone.iter().filter_map(|path| Some(path.parent()?.to_path_buf())));
        dirs.sort();
        dirs.dedup();
        // The relist replaces the typed values. Keep each refusal in Messages before the count.
        if !report.rejected.is_empty() {
            let requested: FxHashMap<_, _> = edits.iter().map(|e| (e.field, &e.new)).collect();
            for (field, why) in &report.rejected {
                let path = ned_platform::path::shown(&fields[*field].entry.path);
                let new = requested[field];
                cx.editor().message_literal(format!("{path} -> {new}: {why}"));
            }
        }
        refresh_dirs(cx, &dirs, &gone);
    });
    report
}

fn record(report: &mut CommitReport, field: usize, result: Result<(), String>) {
    match result {
        Ok(()) => report.applied += 1,
        Err(why) => report.rejected.push((field, Arc::from(why))),
    }
}

/// Editing one permission rewrites all nine positions. Do not restore permissions
/// that changed elsewhere while the listing was open.
async fn change_mode(
    vfs: &dyn Vfs,
    path: &Path,
    entry: &Entry,
    mode: u32,
    cancel: &CancelToken,
) -> Result<(), String> {
    let now = vfs.lstat_many(vec![path.to_owned()]).await.pop().flatten();
    let current = now.as_ref().map(|e| e.stat.mode);
    entry.check(path, now).map_err(|err| err.to_string())?;
    if current == Some(mode) {
        return Ok(());
    }
    if current != Some(entry.ls.mode) {
        return Err("Permissions changed since the directory was listed".to_owned());
    }
    cancel.check().map_err(|err| err.to_string())?;
    vfs.set_permissions(path, mode)
        .await
        .map_err(|err| err.to_string())
}

/// Replace the listed link only after the new link exists, so failure leaves the old one intact.
async fn relink(
    vfs: &dyn Vfs,
    link: &Path,
    entry: &Entry,
    target: &str,
    cancel: &CancelToken,
) -> Result<(), String> {
    let target = Path::new(if target.is_empty() {
        ned_platform::path::NULL_DEVICE
    } else {
        target
    });
    ops::replace_link(vfs, target, link, ops::Link::Retarget(entry), cancel)
        .await
        .map_err(|err| err.to_string())
}

fn temporary_name(path: &Path, n: u32) -> PathBuf {
    let name = path.file_name().map(|f| f.to_string_lossy()).unwrap_or_default();
    // A valid source component can already occupy all 255 bytes.
    let candidate = format!(".#wdired-{name}-{n}");
    if candidate.len() > 255 {
        path.with_file_name(format!(".#wdired-{n}"))
    } else {
        path.with_file_name(candidate)
    }
}

#[derive(Default)]
struct Renamed {
    steps: Vec<(PathBuf, PathBuf)>,
    /// A cross-device move replaces the listed entry with a copy.
    copies: FxHashMap<PathBuf, Entry>,
    circular: bool,
    stopped: bool,
}

async fn rename_all(
    core: &AsyncCx,
    vfs: &dyn Vfs,
    renames: Vec<Rename>,
    visits: &mut MoveVisits,
    report: &mut CommitReport,
    cancel: &CancelToken,
) -> Renamed {
    if renames.is_empty() {
        return Default::default();
    }
    let mut batch = Batch::new(vfs, renames).await;
    let mut copies = FxHashMap::default();
    let mut stopped = !batch.confirm(core, visits, cancel).await;
    let finish_cycle = CancelToken::never();
    while !stopped && let Some(r) = batch.next(cancel).await {
        let step = if batch.in_cycle() { &finish_cycle } else { cancel };
        let mut result = match rename_one(core, &batch, &r, visits, step).await {
            Err(CmdError::Quit) => {
                stopped = true;
                break;
            }
            Ok(Some(copy)) => {
                let (id, entry_time) = copy.moved_identity();
                copies.insert(
                    r.entry.path.clone(),
                    Entry {
                        path: r.to.clone(),
                        id,
                        entry_time,
                        ..(*r.entry).clone()
                    },
                );
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(why) => Err(why.to_string()),
        };
        let left = batch.ended(result.is_ok()).await;
        if let (Err(why), Some(left)) = (&mut result, left) {
            why.push_str(&format!(" ({left})"));
        }
        record(report, r.field, result);
    }
    stopped |= cancel.is_cancelled();
    if stopped {
        for (rename, pending) in batch.plan.renames.iter().zip(&batch.plan.pending) {
            if *pending {
                record(report, rename.field, Err(CmdError::Cancelled.to_string()));
            }
        }
    }
    for (field, result) in batch.settled {
        record(report, field, result);
    }
    Renamed {
        steps: batch.moves,
        copies,
        circular: batch.circular,
        stopped,
    }
}

/// Update paths inside a directory only after its rename succeeds.
pub(crate) struct Batch<'a> {
    vfs: &'a dyn Vfs,
    plan: Plan,
    running: usize,
    staged: Option<usize>,
    /// Includes moves to and from temporary names, in execution order.
    pub(crate) moves: Vec<(PathBuf, PathBuf)>,
    /// Refused or unchanged renames paired with [`Rename::field`].
    pub(crate) settled: Vec<(usize, Result<(), String>)>,
    circular: bool,
}

impl<'a> Batch<'a> {
    pub(crate) async fn new(vfs: &'a dyn Vfs, mut renames: Vec<Rename>) -> Batch<'a> {
        find_places(vfs, &mut renames).await;
        let mut by_target: FxHashMap<PathBuf, usize> = FxHashMap::default();
        for r in &renames {
            *by_target.entry(r.place.clone()).or_default() += 1;
        }
        let mut pending = Vec::new();
        let mut settled = Vec::new();
        for r in renames {
            if by_target.get(&r.place).copied().unwrap_or(0) > 1 {
                settled.push((r.field, Err(DUPLICATE_NAME.to_owned())));
            } else if r.from == r.to {
                settled.push((r.field, Ok(())));
            } else {
                pending.push(r);
            }
        }
        Batch {
            vfs,
            plan: Plan::new(pending),
            running: 0,
            staged: None,
            moves: Vec::new(),
            settled,
            circular: false,
        }
    }

    /// A refusal leaves the source in place. Follow the chain backwards until
    /// every overwrite has an answer, before even staging a cycle.
    async fn confirm(&mut self, core: &AsyncCx, visits: &mut MoveVisits, cancel: &CancelToken) -> bool {
        let plan = &mut self.plan;
        let ready: Vec<_> = plan.ready.iter().copied().filter(|&i| !plan.blocked(i)).collect();
        if ready.is_empty() {
            return true;
        }
        let targets = ready.iter().map(|&i| plan.renames[i].to.clone()).collect();
        let checked = self.vfs.lstat_many_checked(targets).await;
        let mut occupied: Vec<_> = crate::listing::batch_results(ready, checked)
            .filter_map(|(i, target)| {
                (!target.is_err_and(|e| e.kind() == io::ErrorKind::NotFound)).then_some(i)
            })
            .collect();
        while let Some(i) = occupied.pop() {
            if cancel.is_cancelled() {
                return false;
            }
            let r = &mut plan.renames[i];
            let why = match ops::conflict(self.vfs, &r.from, &r.to).await {
                None | Some(Conflict::CaseChange) => continue,
                Some(Conflict::SameFile) => ops::same_file(ops::Kind::Move, &r.from),
                Some(Conflict::Directories | Conflict::Other) => {
                    match confirm_overwrite(core, self.vfs, r, visits, cancel).await {
                        Ok(before) => {
                            r.approval = Some(before);
                            continue;
                        }
                        Err(CmdError::Quit) => return false,
                        Err(err) => err.to_string(),
                    }
                }
            };
            self.settled.push((r.field, Err(why)));
            plan.renamed(i, false);
            if let Some(&waiting) = plan.by_to.get(&plan.renames[i].from) {
                occupied.push(waiting);
            }
        }
        true
    }

    /// May stage the first file of a cycle under a temporary name.
    pub(crate) async fn next(&mut self, cancel: &CancelToken) -> Option<Rename> {
        loop {
            // Finish the cycle so cancellation cannot strand a file under its temporary name.
            if cancel.is_cancelled() && !self.in_cycle() {
                return None;
            }
            while let Some(i) = self.plan.duplicates.pop() {
                if self.plan.pending[i] {
                    self.plan.renamed(i, false);
                    self.settled
                        .push((self.plan.renames[i].field, Err(DUPLICATE_NAME.to_owned())));
                }
            }
            match self.plan.next() {
                Next::Done => return None,
                Next::Rename(i) => {
                    self.running = i;
                    return Some(self.plan.renames[i].clone());
                }
                Next::Aside(i) => {
                    let cycle = self.plan.cycle(i);
                    match aside(self.vfs, &self.plan.renames, &cycle, cancel).await {
                        Ok(tmp) => {
                            self.circular = true;
                            self.moves.push((self.plan.renames[i].from.clone(), tmp.clone()));
                            self.plan.set_aside(i, tmp);
                            self.staged = Some(i);
                        }
                        Err(_) if cancel.is_cancelled() => return None,
                        Err(why) => {
                            for j in cycle {
                                self.plan.renamed(j, false);
                                self.settled.push((self.plan.renames[j].field, Err(why.clone())));
                            }
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn in_cycle(&self) -> bool {
        self.staged.is_some()
    }

    /// Reports where a failed rename left the file if it has neither its old nor its new name.
    pub(crate) async fn ended(&mut self, done: bool) -> Option<String> {
        let i = self.running;
        let mut left = None;
        if self.staged == Some(i) {
            if done {
                self.staged = None;
            } else {
                left = self.restore().await.map(|(_, why)| why);
            }
        }
        if done {
            let r = &self.plan.renames[i];
            self.moves.push((r.from.clone(), r.to.clone()));
        }
        self.plan.renamed(i, done);
        left
    }

    /// A failed or interrupted cycle can end before the staged file's turn.
    /// Restore it only if its old name is still free.
    pub(crate) async fn restore(&mut self) -> Option<(usize, String)> {
        let i = self.staged.take()?;
        let original = self.plan.aside[i].take()?;
        let r = &self.plan.renames[i];
        let tmp = r.from.clone();
        if r.entry.check_at(self.vfs, &tmp).await.is_err()
            || self.vfs.move_new(&tmp, &original).await.is_err()
        {
            return Some((
                r.field,
                format!("file left at {}", ned_platform::path::shown(&tmp)),
            ));
        }
        self.plan.carry(i, &tmp, &original);
        self.moves.push((tmp, original));
        None
    }
}

/// Resolve alternate spellings against sources first, then other destinations.
/// A new name cannot tell us whether its directory ignores case, so try a name already there.
async fn find_places(vfs: &dyn Vfs, renames: &mut [Rename]) {
    let folded = |path: &Path| Some(path.with_file_name(path.file_name()?.to_str()?.to_lowercase()));
    let sources: FxHashSet<PathBuf> = renames.iter().map(|r| r.from.clone()).collect();
    let mut by_folded: FxHashMap<PathBuf, PathBuf> = sources
        .iter()
        .filter_map(|from| Some((folded(from)?, from.clone())))
        .collect();
    let mut ignores_case: FxHashMap<PathBuf, bool> = FxHashMap::default();
    for r in renames.iter_mut().filter(|r| !sources.contains(&r.to)) {
        let Some(key) = folded(&r.to) else {
            continue;
        };
        let place = by_folded.entry(key).or_insert_with(|| r.to.clone());
        if *place == r.to {
            continue;
        }
        let dir = r.to.parent().unwrap_or(&r.to);
        let ignored = match ignores_case.get(dir) {
            Some(&ignored) => ignored,
            None => {
                let probe = if sources.contains(place) {
                    ops::conflict(vfs, place, &r.to).await
                } else {
                    let pair = sources.iter().find_map(|from| {
                        if from.parent() != Some(dir) {
                            return None;
                        }
                        ned_core::files::visit::moves::case_pair(from.clone())
                    });
                    let Some((from, other)) = pair else { continue };
                    ops::conflict(vfs, &from, &other).await
                };
                let ignored = probe == Some(Conflict::CaseChange);
                ignores_case.insert(dir.to_owned(), ignored);
                ignored
            }
        };
        if ignored {
            r.place.clone_from(place);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Rename(usize),
    Aside(usize),
    Done,
}

/// A rename waits for its destination to be vacated. Break cycles with a temporary name.
struct Plan {
    renames: Vec<Rename>,
    pending: Vec<bool>,
    aside: Vec<Option<PathBuf>>,
    left: usize,
    by_from: FxHashMap<PathBuf, usize>,
    /// Indexed by the entry the destination names ([`Rename::place`]).
    by_to: FxHashMap<PathBuf, usize>,
    /// Renames that came to share a target when a directory moved.
    duplicates: Vec<usize>,
    /// For each directory rename, the renames starting or ending inside it.
    inside: FxHashMap<usize, Vec<usize>>,
    ready: Vec<usize>,
    /// All earlier renames are done. Resume the search for a cycle here.
    cursor: usize,
}

impl Plan {
    fn new(renames: Vec<Rename>) -> Plan {
        let by_from: FxHashMap<PathBuf, usize> = renames
            .iter()
            .enumerate()
            .map(|(i, r)| (r.from.clone(), i))
            .collect();
        let by_to = renames
            .iter()
            .enumerate()
            .map(|(i, r)| (r.place.clone(), i))
            .collect();
        let mut inside: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
        let dirs: FxHashMap<&Path, usize> = renames
            .iter()
            .enumerate()
            .filter(|(_, r)| r.entry.is_dir)
            .map(|(i, r)| (r.from.as_path(), i))
            .collect();
        if !dirs.is_empty() {
            for (i, r) in renames.iter().enumerate() {
                let holders = r.from.ancestors().skip(1).chain(r.to.ancestors().skip(1));
                for holder in holders.filter_map(|a| dirs.get(a)).filter(|&&h| h != i) {
                    let list = inside.entry(*holder).or_default();
                    if list.last() != Some(&i) {
                        list.push(i);
                    }
                }
            }
        }
        let n = renames.len();
        Plan {
            renames,
            pending: vec![true; n],
            aside: vec![None; n],
            left: n,
            by_from,
            by_to,
            duplicates: Vec::new(),
            inside,
            ready: (0..n).rev().collect(),
            cursor: 0,
        }
    }

    fn blocked(&self, i: usize) -> bool {
        self.by_from
            .get(&self.renames[i].place)
            .is_some_and(|&other| other != i)
    }

    /// Follow the rename waiting for each source until the first name comes around again.
    fn cycle(&self, first: usize) -> Vec<usize> {
        std::iter::successors(Some(first), |&i| {
            self.by_to
                .get(&self.renames[i].from)
                .copied()
                .filter(|&j| j != first)
        })
        .take(self.left)
        .collect()
    }

    fn next(&mut self) -> Next {
        while let Some(i) = self.ready.pop() {
            if self.pending[i] && !self.blocked(i) {
                return Next::Rename(i);
            }
        }
        if self.left == 0 {
            return Next::Done;
        }
        while !self.pending[self.cursor] {
            self.cursor += 1;
        }
        let i = self.cursor;
        if self.aside[i].is_some() || !self.blocked(i) {
            // After a failed cycle step or a duplicate target, let the overwrite prompt decide.
            return Next::Rename(i);
        }
        Next::Aside(i)
    }

    fn renamed(&mut self, i: usize, ok: bool) {
        self.pending[i] = false;
        self.left -= 1;
        let Rename { from, to, .. } = self.renames[i].clone();
        self.forget(i);
        // Even if the move failed, the waiting rename can still ask to overwrite the file.
        if let Some(&waiting) = self.by_to.get(&from) {
            self.ready.push(waiting);
        }
        if ok {
            self.carry(i, &from, &to);
        }
    }

    fn set_aside(&mut self, i: usize, tmp: PathBuf) {
        let from = std::mem::replace(&mut self.renames[i].from, tmp.clone());
        self.by_from.remove(&from);
        self.by_from.insert(tmp.clone(), i);
        if let Some(&waiting) = self.by_to.get(&from) {
            self.ready.push(waiting);
        }
        self.carry(i, &from, &tmp);
        self.aside[i] = Some(from);
    }

    fn forget(&mut self, i: usize) {
        let r = &self.renames[i];
        if self.by_from.get(&r.from) == Some(&i) {
            self.by_from.remove(&r.from);
        }
        if self.by_to.get(&r.place) == Some(&i) {
            self.by_to.remove(&r.place);
        }
    }

    fn carry(&mut self, i: usize, from: &Path, to: &Path) {
        let Some(mut inside) = self.inside.get(&i).cloned() else {
            return;
        };
        // A rename may now be inside its parent at both ends. Process it once,
        // in listing order, and carry only children, never the vacated name itself.
        inside.sort_unstable();
        inside.dedup();
        inside.retain(|&j| self.pending[j] && j != i);
        let moved = |path: &Path| {
            path.strip_prefix(from)
                .ok()
                .filter(|rest| !rest.as_os_str().is_empty())
                .map(|rest| to.join(rest))
        };
        for &j in &inside {
            if let Some(new) = moved(&self.renames[j].from) {
                let old = std::mem::replace(&mut self.renames[j].from, new.clone());
                self.by_from.remove(&old);
                self.by_from.insert(new, j);
            }
            if let Some(new) = moved(&self.renames[j].to) {
                self.renames[j].to = new;
            }
            if let Some(new) = moved(&self.renames[j].place) {
                let old = std::mem::replace(&mut self.renames[j].place, new.clone());
                self.by_to.remove(&old);
                if let Some(other) = self.by_to.insert(new, j) {
                    self.duplicates.extend([other, j]);
                }
            }
            self.ready.push(j);
        }
        // A directory can move into another one mid-cycle. When the new parent
        // leaves its temporary name, its new children must follow it too.
        for parent in to.ancestors().skip(1).take_while(|p| !from.starts_with(p)) {
            if let Some(&holder) = self.by_from.get(parent)
                && self.renames[holder].entry.is_dir
            {
                self.inside.entry(holder).or_default().extend(&inside);
            }
        }
    }
}

async fn aside(
    vfs: &dyn Vfs,
    renames: &[Rename],
    cycle: &[usize],
    cancel: &CancelToken,
) -> Result<PathBuf, String> {
    let r = &renames[cycle[0]];
    for n in 0..ops::TEMPORARY_NAMES {
        cancel.check().map_err(|err| err.to_string())?;
        // A stale row can strand the first file once another takes its name.
        // Check the entire cycle on each attempt, with the file to move last.
        let paths = cycle.iter().rev().map(|&i| renames[i].from.clone()).collect();
        let mut found = vfs.lstat_many(paths).await.into_iter();
        for &i in cycle.iter().rev() {
            let source = &renames[i];
            source
                .entry
                .check(&source.from, found.next().flatten())
                .map_err(|err| err.to_string())?;
        }

        cancel.check().map_err(|err| err.to_string())?;
        let tmp = temporary_name(&r.from, n);
        match vfs.move_new(&r.from, &tmp).await {
            Ok(()) => return Ok(tmp),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    Err("No temporary name is free".to_owned())
}

async fn rename_one(
    core: &AsyncCx,
    batch: &Batch<'_>,
    r: &Rename,
    visits: &mut MoveVisits,
    step: &CancelToken,
) -> Result<Option<EntryId>, CmdError> {
    let vfs = batch.vfs;
    let io_error = |err: io::Error| CmdError::user(err.to_string());
    let mut approved = r.approval.clone();
    if let Some(parent) = r.to.parent().filter(|p| Some(*p) != r.from.parent()) {
        vfs.create_dir_all(parent).await.map_err(io_error)?;
    }
    let clash = ops::conflict(vfs, &r.from, &r.to).await;
    // Renaming one hard link over another to the same file would leave both names in place.
    if clash == Some(Conflict::SameFile) {
        return Err(CmdError::user(ops::same_file(ops::Kind::Move, &r.from)));
    }
    if clash.is_none() && approved.is_none() {
        r.entry.check_at(vfs, &r.from).await.map_err(io_error)?;
        visits.check_free(core, &r.from, &r.to, step).await?;
        match vfs.move_cancellable(&r.from, &r.to, false, step.clone()).await {
            // A file appeared after the lookup.
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            result => return result.map_err(io_error),
        }
    }
    // Changing only the case of the same entry needs no overwrite prompt.
    if approved.is_none() && clash != Some(Conflict::CaseChange) {
        // Once a row moved, quitting a new question could no longer leave the listing intact.
        if !batch.moves.is_empty() {
            return Err(exists(&r.to));
        }
        approved = Some(confirm_overwrite(core, vfs, r, visits, step).await?);
    }
    r.entry.check_at(vfs, &r.from).await.map_err(io_error)?;
    if clash != Some(Conflict::CaseChange) {
        visits.check(core, &r.from, &r.to, step).await?;
    }
    if let Some(before) = approved
        && ops::approval(vfs, &r.to).await.ok() != Some(before)
    {
        return Err(CmdError::user(REPLACED));
    }
    vfs.move_cancellable(&r.from, &r.to, true, step.clone())
        .await
        .map_err(io_error)
}

fn exists(path: &Path) -> CmdError {
    CmdError::user(format!("{} exists", ned_platform::path::shown(path)))
}

async fn confirm_overwrite(
    core: &AsyncCx,
    vfs: &dyn Vfs,
    r: &Rename,
    visits: &mut MoveVisits,
    cancel: &CancelToken,
) -> Result<ops::Approval, CmdError> {
    visits.check(core, &r.from, &r.to, cancel).await?;
    let before = ops::approval(vfs, &r.to).await;
    let Ok(Some(asker)) = Asker::for_task(core, cancel.clone()) else {
        return Err(CmdError::Quit);
    };
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(format!(
            "File {} exists; overwrite? ",
            ned_platform::path::shown(&r.to)
        )),
    };
    match ask(core, asker, &spec, None).await {
        Ok(ArgValue::Bool(true)) => before.map_err(|err| CmdError::user(err.to_string())),
        Ok(ArgValue::Bool(false)) => Err(exists(&r.to)),
        _ => Err(CmdError::Quit),
    }
}

/// The refresh replaces all edited text, so each view must track its file through the renames.
fn keep_point(ed: &mut ned_core::Editor, buf: BufferId, moves: &buffer::MoveIndex<'_>) {
    let views: Vec<(ned_base::ViewId, ned_base::Pos)> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buf)
        .map(|(id, v)| (id, v.sels.primary().head))
        .collect();
    for (view, head) in views {
        let Some((_, tag)) = buffer::entry_at(ed, buf, head) else {
            continue;
        };
        let path = buffer::moved(&tag.entry.path, moves).unwrap_or_else(|| tag.entry.path.clone());
        if let Some(key) = buffer::state(ed, buf).and_then(|d| buffer::key_in(d, &path)) {
            buffer::place_after_render(ed, view, buf, Spot::Entry(Arc::from(key)));
        }
    }
}

pub(crate) fn target() -> Rc<dyn EditTarget> {
    Rc::new(NameEdit::default())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let editing = reg.keymap(grammar::EDIT_MAP);
    let doc = "Edit names, link targets and permissions in a directory listing. Each entry keeps its line.";
    map::define(reg, EDIT_MAP, Some(Arc::from(doc)), Some(&[editing]))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn edits_preserve_the_characters_behind_question_marks() {
        for (old, new, expected) in [
            ("plain", "what?", Some("what?")),
            ("?", "??", Some("??")),
            ("a\tb", "new-a?b", Some("new-a\tb")),
            ("a\tb", "ab", Some("ab")),
            ("?\na", "??b", Some("?\nb")),
            ("?\na", "?b", None),
            ("a\tb", "a??b", None),
        ] {
            assert_eq!(actual_name(old, new).as_deref(), expected);
        }
    }

    fn move_tree(fs: &mut BTreeSet<PathBuf>, from: &Path, to: &Path) -> bool {
        let moved: Vec<PathBuf> = fs
            .range(from.to_path_buf()..)
            .take_while(|p| p.starts_with(from))
            .cloned()
            .collect();
        for p in &moved {
            fs.remove(p);
            let rest = p.strip_prefix(from).map(Path::to_path_buf).unwrap_or_default();
            fs.insert(if rest.as_os_str().is_empty() {
                to.to_path_buf()
            } else {
                to.join(rest)
            });
        }
        !moved.is_empty()
    }

    fn simulate(files: &[&str], renames: &[(&str, &str)], dirs: bool) -> (Vec<String>, usize) {
        let mut fs: BTreeSet<PathBuf> = files.iter().map(PathBuf::from).collect();
        let renames = renames
            .iter()
            .enumerate()
            .map(|(field, (from, to))| rename(field, from, to, dirs))
            .collect();
        let mut plan = Plan::new(renames);
        let mut tmps = 0;
        loop {
            match plan.next() {
                Next::Done => break,
                Next::Rename(i) => {
                    let r = plan.renames[i].clone();
                    assert!(!fs.contains(&r.to), "nothing is in the way of {r:?}");
                    let ok = move_tree(&mut fs, &r.from, &r.to);
                    plan.renamed(i, ok);
                }
                Next::Aside(i) => {
                    tmps += 1;
                    let from = plan.renames[i].from.clone();
                    let tmp = PathBuf::from(format!("/tmp{tmps}"));
                    move_tree(&mut fs, &from, &tmp);
                    plan.set_aside(i, tmp);
                }
            }
        }
        (
            fs.into_iter()
                .map(|p| ned_platform::path::shown(&p).into_owned())
                .collect(),
            tmps,
        )
    }

    fn rename(field: usize, from: &str, to: &str, is_dir: bool) -> Rename {
        let entry = Entry {
            key: Arc::from(from),
            path: from.into(),
            id: None,
            entry_time: None,
            ls: Default::default(),
            is_dir,
            broken: false,
            depth: 0,
        };
        Rename::new(field, Arc::new(entry), to.into())
    }

    #[test]
    fn a_target_spelled_in_another_case_waits_for_the_file_it_names() {
        let placed = |field, from: &str, to: &str, place: &str| Rename {
            place: place.into(),
            ..rename(field, from, to, false)
        };
        let mut plan = Plan::new(vec![
            placed(0, "/a", "/B", "/b"),
            placed(1, "/b", "/c", "/c"),
            placed(2, "/x", "/X", "/x"),
        ]);
        let mut order = Vec::new();
        while let Next::Rename(i) = plan.next() {
            order.push(i);
            plan.renamed(i, true);
        }
        assert_eq!(order, [1, 0, 2], "b leaves first, and x waits for nothing");
    }

    #[test]
    fn a_child_can_take_the_name_vacated_by_its_parent() {
        let (after, tmps) = simulate(
            &["/a", "/a/first", "/b", "/b/keep"],
            &[("/a", "/b"), ("/a/first", "/a"), ("/b", "/a/first")],
            true,
        );
        assert_eq!(after, ["/a", "/b", "/b/first", "/b/first/keep"]);
        assert_eq!(tmps, 1);
    }

    #[test]
    fn a_second_swap_follows_a_directory_moved_into_the_first_swap() {
        let (after, tmps) = simulate(
            &["/a", "/a/first", "/aa", "/aa/keep", "/b", "/b/next", "/b/other"],
            &[
                ("/a", "/b"),
                ("/a/first", "/b/other"),
                ("/aa", "/b/next"),
                ("/b", "/a/first"),
                ("/b/next", "/aa"),
                ("/b/other", "/a"),
            ],
            true,
        );
        assert_eq!(
            after,
            [
                "/a",
                "/aa",
                "/b",
                "/b/first",
                "/b/first/next",
                "/b/first/next/keep",
                "/b/first/other"
            ]
        );
        assert_eq!(tmps, 2);
    }

    #[test]
    fn long_chains_and_many_renames_plan_in_linear_time() {
        const N: usize = 20_000;
        let names: Vec<String> = (0..=N).map(|i| format!("/f{i}")).collect();
        let files: Vec<&str> = names[..N].iter().map(String::as_str).collect();
        let chain: Vec<(&str, &str)> = (0..N)
            .map(|i| (names[i].as_str(), names[i + 1].as_str()))
            .collect();
        let (after, tmps) = simulate(&files, &chain, false);
        assert_eq!((after.len(), tmps), (N, 0));
        assert!(!after.contains(&"/f0".to_owned()) && after.contains(&format!("/f{N}")));
        let mut cycle = chain;
        cycle.pop();
        cycle.push((names[N - 1].as_str(), names[0].as_str()));
        let (after, tmps) = simulate(&files, &cycle, true);
        assert_eq!((after.len(), tmps), (N, 1), "one temporary name breaks one cycle");
    }
}
