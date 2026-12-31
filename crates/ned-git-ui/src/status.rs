// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Status defers staged and unstaged file lists and their hunks until the sections open.

use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::task::Poll;

use ned_base::{BufferId, CancelToken, FaceId, KeymapId};
use ned_core::command::{ArgSpec, ArgValue, Args};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::list::index::{Item, ItemKind, Visit};
use ned_core::mode::ModeDef;
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::{SectionSpec, SectionWriter};
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::{Dedication, DisplayAction, display_rule, ops};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::parse::diff::{FileDiff, FileStatus};
use ned_git::parse::log::{LogEntry, StashEntry};
use ned_git::parse::refs::short_name;
use ned_git::parse::sequencer::{Sequence, SequenceCommit, SequenceKind};
use ned_git::parse::status_v2::Change as FileChange;
use ned_git::repo::class::Classes;
use ned_git::repo::snapshot::StatusLog;
use ned_git::{GitError, RepoHandle, RepoSnapshot, Scopes};
use parking_lot::Mutex;

use crate::AsyncRun;
use crate::bisect::{self, BisectSections};
use crate::diff_look::DiffStyle;
use crate::extras;
use crate::log::{self, AuthorDate, ListMargin, Margin};
use crate::sections::{
    self, Change, Faces, GIT_MODE, GitView, HUNK_MAP, HunkPart, RepoUi, SectionData, What, buffer_dir,
    git_error, mode_def,
};
use crate::stash;
use crate::status_look;

pub const STATUS_MODE: &str = "git-status";

pub(crate) const LABEL_WIDTH: usize = 10;

#[derive(Clone)]
pub struct Sections {
    faces: Faces,
    style: DiffStyle,
    hunk_map: KeymapId,
    stash_map: Option<KeymapId>,
    file_map: Option<KeymapId>,
    bisect: BisectSections,
    ui: Arc<RepoUi>,
}

impl Sections {
    pub fn new(ed: &mut Editor, repo: &RepoHandle) -> Result<Sections, CmdError> {
        let missing = || CmdError::user("git is not set up");
        let faces = Faces::of(ed).ok_or_else(missing)?;
        let hunk_map = ed.reg.keymaps.id(HUNK_MAP).ok_or_else(missing)?;
        Ok(Sections {
            faces,
            style: DiffStyle::of(ed)?,
            hunk_map,
            stash_map: ed.reg.keymaps.id(stash::STASH_SECTION_MAP),
            file_map: ed.reg.keymaps.id(extras::FILE_MAP),
            bisect: bisect::sections_of(ed, repo),
            ui: sections::repo_ui(ed, repo),
        })
    }

    /// Combined diffs stay unified even when side-by-side layout is enabled.
    pub(crate) fn with_layout(&self, on: bool) -> Self {
        let mut sections = self.clone();
        sections.style.side_by_side = on;
        sections
    }

    pub fn faces(&self) -> &Faces {
        &self.faces
    }

    pub fn style(&self) -> &DiffStyle {
        &self.style
    }

    pub fn hunk_map(&self) -> KeymapId {
        self.hunk_map
    }

    pub(crate) fn file_spec(&self, value: &str) -> SectionSpec {
        with_keymap(SectionSpec::new("file", value), self.file_map)
    }

    /// Large diffs show a stub until `fold.toggle` loads them. Folding again clears the loaded state.
    pub fn file(
        &self,
        w: &mut SectionWriter,
        snapshot: &Arc<RepoSnapshot>,
        change: Change,
        file: usize,
        hidden: bool,
    ) {
        write_file(w, self, snapshot, change, file, hidden);
    }

    pub fn error(&self, w: &mut SectionWriter, snapshot: &Arc<RepoSnapshot>) {
        let Some(error) = self.ui.error() else {
            return;
        };
        let spec = SectionSpec::new("error", "").item(SectionData::item(snapshot, What::Error));
        w.section_with(spec, |w| {
            w.insert("GitError! ", Some(self.faces.heading));
            w.insert(first_line(&error), Some(self.faces.error));
            w.heading("  [Type $ for details]", None);
        });
    }

    pub fn headers(&self, w: &mut SectionWriter, snapshot: &RepoSnapshot) {
        let faces = &self.faces;
        let refs = &snapshot.refs;
        w.section("headers", "", |w| {
            match (&refs.head, &snapshot.head) {
                (Some(head), _) => {
                    w.insert(&label("Head"), None);
                    w.insert(&head.name, Some(faces.branch_local));
                    w.insert(" ", None);
                    write_subject(w, &head.subject, faces);
                }
                (None, head) if head.unborn => {
                    w.insert("In the beginning there was darkness", None);
                }
                (None, head) => {
                    w.insert(&label("Head"), None);
                    let name = head
                        .branch
                        .as_deref()
                        .or_else(|| head.oid.as_deref().map(short_oid))
                        .unwrap_or("");
                    w.insert(name, Some(faces.branch_local));
                }
            }
            w.heading("", None);
            if let (Some(upstream), Some(full)) = (&refs.upstream, &snapshot.head.upstream) {
                let name = if snapshot.head.rebase { "Rebase" } else { "Merge" };
                w.insert(&label(name), None);
                write_upstream(w, faces, full);
                w.insert(" ", None);
                write_subject(w, &upstream.subject, faces);
                w.line("", None);
            }
            if let Some(push) = &refs.push {
                w.insert(&label("Push"), None);
                w.insert(&push.name, Some(faces.branch_remote));
                w.insert(" ", None);
                write_subject(w, &push.subject, faces);
                w.line("", None);
            }
            if refs.tag.is_some() || refs.next_tag.is_some() {
                w.section_with(header_row("tags"), |w| self.tags(w, snapshot));
            }
            if let Some(names) = &snapshot.left_out {
                w.section_with(header_row("blocked"), |w| {
                    w.insert(&label("Blocked"), None);
                    w.insert(names, Some(faces.warning));
                    w.line(
                        " (named only by the repository itself; project.review_trust)",
                        None,
                    );
                });
            }
            w.line("", None);
        });
    }

    /// The counts are commits since the previous tag and until the next one.
    fn tags(&self, w: &mut SectionWriter, snapshot: &RepoSnapshot) {
        let faces = &self.faces;
        let refs = &snapshot.refs;
        let tags: Vec<(&str, u32, FaceId)> = refs
            .tag
            .iter()
            .map(|t| (t.tag.as_str(), t.distance, faces.branch_local))
            .chain(
                refs.next_tag
                    .iter()
                    .map(|t| (t.tag.as_str(), t.distance, faces.tag)),
            )
            .collect();
        w.insert(&label(if tags.len() > 1 { "Tags" } else { "Tag" }), None);
        for (i, (tag, distance, count)) in tags.into_iter().enumerate() {
            if i > 0 {
                w.insert(", ", None);
            }
            w.insert(tag, Some(faces.tag));
            w.insert(" (", None);
            w.insert(&distance.to_string(), Some(count));
            w.insert(")", None);
        }
        w.line("", None);
    }

    fn sequence(&self, w: &mut SectionWriter, snapshot: &RepoSnapshot, stopped: Option<(&str, FaceId)>) {
        let Some(sequence) = snapshot.sequence.as_ref() else {
            return;
        };
        // A bisect shows in its own sections, headed by the output's `Bisecting` line.
        if sequence.kind == SequenceKind::Bisect {
            return;
        }
        let faces = &self.faces;
        w.section("sequence", "", |w| {
            w.heading(&sequence_heading(sequence), Some(faces.heading));
            if matches!(sequence.kind, SequenceKind::Rebase { .. }) {
                self.rebase_rows(w, snapshot, sequence, stopped);
                w.line("", None);
                return;
            }
            for step in &sequence.todo {
                let oid = step.oid.as_deref().map(short_oid).unwrap_or_default();
                w.insert(&step.action, None);
                w.insert(" ", None);
                w.insert(oid, Some(faces.hash));
                w.line(&format!(" {}", step.rest), None);
            }
            if let Some(stopped) = &sequence.stopped {
                w.insert("stop ", Some(faces.warning));
                w.line(short_oid(stopped), Some(faces.hash));
            }
            for step in sequence.done.iter().rev() {
                let oid = step.oid.as_deref().map(short_oid).unwrap_or_default();
                w.insert("done ", Some(faces.context));
                w.insert(oid, Some(faces.hash));
                w.line(&format!(" {}", step.rest), None);
            }
            if let Some(onto) = &sequence.onto {
                w.insert("onto ", None);
                w.line(short_oid(onto), Some(faces.hash));
            }
            w.line("", None);
        });
    }

    /// The last step to apply comes first. We skip patch ID and tree comparisons for stopped commits.
    fn rebase_rows(
        &self,
        w: &mut SectionWriter,
        snapshot: &RepoSnapshot,
        sequence: &Sequence,
        label: Option<(&str, FaceId)>,
    ) {
        let faces = &self.faces;
        let row =
            |w: &mut SectionWriter, kind: &str, face: Option<FaceId>, (abbrev, subject): (&str, &str)| {
                w.insert(kind, face);
                w.insert(" ", None);
                w.insert(abbrev, Some(faces.hash));
                if subject.is_empty() {
                    w.line("", None);
                } else {
                    w.line(&format!(" {subject}"), None);
                }
            };
        for step in sequence.todo.iter().rev() {
            match step.oid.as_deref() {
                Some(oid) => row(w, &step.action, None, (short_oid(oid), &step.rest)),
                None => {
                    w.line(format!("{} {}", step.action, step.rest).trim_end(), None);
                }
            }
        }
        let head = snapshot.head.oid.as_deref();
        let made = |oid: &str| sequence.rewritten.iter().any(|c| c.oid == oid);
        let stop = sequence.stopped.as_deref();
        if let Some(stopped) = stop.filter(|oid| !made(oid)) {
            // The commit is known before porcelain can fill its four-column label.
            let (kind, face) = label.map_or(("    ", None), |(kind, face)| (kind, Some(face)));
            row(w, kind, face, summary(sequence.stopped_commit.as_ref(), stopped));
        }
        for commit in &sequence.rewritten {
            let at_head = head == Some(commit.oid.as_str());
            let (kind, face) = match (stop == Some(commit.oid.as_str()), at_head) {
                (true, true) => ("stop", faces.added),
                (true, false) => ("like", faces.added),
                (false, true) => ("done", faces.keyword),
                (false, false) => ("done", faces.context),
            };
            row(w, kind, Some(face), (&commit.abbrev, &commit.subject));
        }
        if let Some(onto) = &sequence.onto {
            let face = if head == Some(onto.as_str()) {
                faces.keyword
            } else {
                faces.context
            };
            row(
                w,
                "onto",
                Some(face),
                summary(sequence.onto_commit.as_ref(), onto),
            );
        }
    }

    pub fn untracked(&self, w: &mut SectionWriter, snapshot: &Arc<RepoSnapshot>, hidden: bool) {
        let count = snapshot.status.untracked().count();
        if count == 0 {
            return;
        }
        let spec = SectionSpec::new("untracked", "")
            .hidden(hidden)
            .item(SectionData::item(snapshot, What::List(Change::Untracked)));
        w.section_with(spec, |w| {
            sections::counted_heading(w, &self.faces, "Untracked files", count);
            for path in snapshot.status.untracked() {
                let spec = self
                    .file_spec(&sections::path_identity(path))
                    .item(SectionData::item(snapshot, What::Untracked(path.clone())));
                w.section_with(spec, |w| {
                    w.heading(&path.heading(), None);
                });
            }
            w.line("", None);
        });
    }

    pub fn changes(&self, w: &mut SectionWriter, snapshot: &Arc<RepoSnapshot>, change: Change, hidden: bool) {
        let Some(diff) = sections::diff_of(snapshot, change) else {
            return;
        };
        if diff.is_empty() {
            return;
        }
        let (ty, title, other) = match change {
            Change::Staged => ("staged", "Staged changes", "unstaged"),
            Change::Unstaged | Change::Untracked => ("unstaged", "Unstaged changes", "staged"),
        };
        // A list that empties gives way to the other one.
        let spec = SectionSpec::new(ty, "")
            .hidden(hidden)
            .related(other)
            .item(SectionData::item(snapshot, What::List(change)));
        let files = diff.files.len();
        let sections = self.clone();
        let body = Arc::clone(snapshot);
        w.section_with(spec, |w| {
            sections::counted_heading(w, &self.faces, title, files);
            // Only individual files get size limits so even a large list shows every filename.
            w.deferred(Arc::new(move |w: &mut SectionWriter| {
                sections.files(w, &body, change)
            }));
        });
    }

    fn files(&self, w: &mut SectionWriter, snapshot: &Arc<RepoSnapshot>, change: Change) {
        let Some(diff) = sections::diff_of(snapshot, change) else {
            return;
        };
        for file in 0..diff.files.len() {
            self.file(w, snapshot, change, file, true);
        }
        w.line("", None);
    }

    fn stash_spec(&self, value: &str) -> SectionSpec {
        with_keymap(SectionSpec::new("stash", value), self.stash_map)
    }

    fn stashes(
        &self,
        w: &mut SectionWriter,
        snapshot: &Arc<RepoSnapshot>,
        rows: &StashRows,
        margin: Option<AuthorDate<'_>>,
    ) {
        let autostash = rows
            .sequence
            .iter()
            .find_map(|s| s.autostash.as_deref().map(|oid| (s, oid)));
        if rows.entries.is_empty() && autostash.is_none() {
            return;
        }
        let faces = &self.faces;
        let count = rows.entries.len() + usize::from(autostash.is_some());
        w.section_with(SectionSpec::new("stashes", "").hidden(true), |w| {
            sections::counted_heading(w, faces, "Stashes", count);
            if let Some((sequence, oid)) = autostash {
                let rev: Arc<str> = Arc::from(oid);
                let spec = self
                    .stash_spec("autostash")
                    .item(SectionData::item(snapshot, What::Stash(rev)));
                w.section_with(spec, |w| {
                    w.insert("AUTOSTASH", Some(faces.hash));
                    w.heading(&format!(" {}", autostash_subject(sequence)), None);
                });
            }
            for stash in rows.entries.iter() {
                let rev: Arc<str> = Arc::from(stash.selector.as_str());
                let spec = self
                    .stash_spec(&stash.oid)
                    .item(SectionData::item(snapshot, What::Stash(rev)));
                w.section_with(spec, |w| {
                    stash::write_heading(w, faces, stash, &stash.selector, &stash.message, margin)
                });
            }
            w.line("", None);
        });
    }

    fn commit(
        &self,
        w: &mut SectionWriter,
        snapshot: &Arc<RepoSnapshot>,
        entry: &LogEntry,
        margin: Option<AuthorDate<'_>>,
    ) {
        let faces = &self.faces;
        let rev: Arc<str> = Arc::from(entry.oid.as_str());
        let spec =
            SectionSpec::new("commit", &entry.oid).item(SectionData::item(snapshot, What::Commit(rev)));
        w.section_with(spec, |w| {
            w.insert(&entry.short, Some(faces.hash));
            let labels = decorations(entry, faces);
            for &(name, face) in &labels {
                w.insert(" ", None);
                w.insert(name, Some(face));
            }
            w.insert(" ", None);
            write_subject(w, &entry.subject, faces);
            if let Some(margin) = margin {
                let used = log::cells(&entry.short)
                    + 1
                    + log::refs_width(labels.iter().map(|&(name, _)| name))
                    + log::cells(&entry.subject);
                margin.write(w, used, &entry.author, entry.time);
            }
            w.heading("", None);
        });
    }
}

/// A ref can arrive above these rows. Keep point on the same row without
/// adding a stop to next-section navigation.
fn header_row(name: &str) -> SectionSpec {
    SectionSpec::new("headers", name).item(Item::new(ItemKind::Entry))
}

fn label(name: &str) -> String {
    format!("{:<LABEL_WIDTH$}", format!("{name}:"))
}

pub(crate) fn header_label(line: &str) -> Option<&str> {
    let column = line.get(..LABEL_WIDTH)?;
    let (name, rest) = column.split_once(':')?;
    let named = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphabetic());
    (named && rest.bytes().all(|b| b == b' ')).then_some(name)
}

/// Rebase runs `git stash create autostash` on the branch being rebased.
fn autostash_subject(sequence: &Sequence) -> String {
    let branch = sequence.head_name.as_deref().map_or("(no branch)", short_name);
    format!("On {branch}: autostash")
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

pub(crate) fn short_oid(oid: &str) -> &str {
    oid.get(..7).unwrap_or(oid)
}

fn with_keymap(spec: SectionSpec, map: Option<KeymapId>) -> SectionSpec {
    match map {
        Some(map) => spec.keymap(map),
        None => spec,
    }
}

fn summary<'a>(commit: Option<&'a SequenceCommit>, oid: &'a str) -> (&'a str, &'a str) {
    commit.map_or((short_oid(oid), ""), |c| (c.abbrev.as_str(), c.subject.as_str()))
}

fn sequence_heading(sequence: &Sequence) -> String {
    let short = |r: &Option<String>| r.as_deref().map(short_name).unwrap_or("HEAD").to_owned();
    match sequence.kind {
        SequenceKind::Rebase { .. } => {
            let onto = sequence.onto.as_deref().map(short_oid).unwrap_or("");
            format!("Rebasing {} onto {onto}", short(&sequence.head_name))
        }
        SequenceKind::Am => match sequence.patches {
            Some((at, of)) => format!("Applying patches ({at}/{of})"),
            None => "Applying patches".to_owned(),
        },
        SequenceKind::CherryPick => "Cherry Picking".to_owned(),
        SequenceKind::Revert => "Reverting".to_owned(),
        SequenceKind::Merge => {
            let heads: Vec<&str> = sequence.heads.iter().map(|h| short_oid(h)).collect();
            format!("Merging {}:", heads.join(" "))
        }
        SequenceKind::Bisect => "Bisecting".to_owned(),
    }
}

pub(crate) fn write_subject(w: &mut SectionWriter, subject: &str, faces: &Faces) {
    let mut rest = subject;
    while let Some(open) = rest.find('[') {
        let Some(close) = rest[open..].find(']').map(|c| open + c + 1) else {
            break;
        };
        w.insert(&rest[..open], None);
        w.insert(&rest[open..close], Some(faces.keyword));
        rest = &rest[close..];
    }
    w.insert(rest, None);
}

/// A local upstream and a remote-tracking ref can have the same display name.
pub(crate) fn write_upstream(w: &mut SectionWriter, faces: &Faces, full: &str) {
    let face = if full.starts_with("refs/heads/") {
        faces.branch_local
    } else {
        faces.branch_remote
    };
    w.field(short_name(full), face, Arc::from(full));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefKind {
    Head,
    Local,
    Remote,
    Tag,
}

/// A remote's `HEAD` only affects the face of the branch it names.
pub(crate) fn ref_labels(entry: &LogEntry) -> Vec<(&str, RefKind)> {
    entry
        .refs
        .iter()
        .map(|r| match r.strip_prefix("HEAD -> ") {
            Some(branch) => (branch, true),
            None => (r.as_str(), false),
        })
        .filter(|(r, _)| !(r.starts_with("refs/remotes/") && r.ends_with("/HEAD")) && *r != "HEAD")
        .map(|(r, head)| match r.strip_prefix("tag: ") {
            Some(tag) => (short_name(tag), RefKind::Tag),
            None if r.starts_with("refs/remotes/") => (short_name(r), RefKind::Remote),
            None if head => (short_name(r), RefKind::Head),
            None => (short_name(r), RefKind::Local),
        })
        .collect()
}

pub(crate) fn decorations<'a>(entry: &'a LogEntry, faces: &Faces) -> Vec<(&'a str, FaceId)> {
    ref_labels(entry)
        .into_iter()
        .map(|(name, kind)| {
            let face = match kind {
                RefKind::Tag => faces.tag,
                RefKind::Remote => faces.branch_remote,
                RefKind::Head | RefKind::Local => faces.branch_local,
            };
            (name, face)
        })
        .collect()
}

/// The status column of a file heading: the label in 10 columns and a space.
pub(crate) const STATUS_WIDTH: usize = 11;

pub(crate) fn file_heading(file: &FileDiff) -> String {
    let name = match (&file.orig, file.status) {
        (Some(orig), FileStatus::Renamed | FileStatus::Copied) => {
            format!("{} -> {}", orig.heading(), file.path.heading())
        }
        _ => file.path.heading().into_owned(),
    };
    let binary = if file.binary { " (binary)" } else { "" };
    let label = STATUS_WIDTH - 1;
    format!("{:<label$} {name}{binary}", file.status.label())
}

pub(crate) fn heading_status(line: &str) -> Option<FileStatus> {
    let column = line.get(..STATUS_WIDTH)?;
    [
        FileStatus::Modified,
        FileStatus::New,
        FileStatus::Deleted,
        FileStatus::Renamed,
        FileStatus::Unmerged,
    ]
    .into_iter()
    .find(|status| column.trim_end() == status.label())
}

fn write_file(
    w: &mut SectionWriter,
    s: &Sections,
    snapshot: &Arc<RepoSnapshot>,
    change: Change,
    file: usize,
    hidden: bool,
) {
    let Some(diff) = sections::diff_of(snapshot, change).and_then(|d| d.files.get(file)) else {
        return;
    };
    let spec = s
        .file_spec(&sections::path_identity(&diff.path))
        .hidden(hidden || diff.is_deferred())
        .item(SectionData::item(snapshot, What::File { change, file }));
    let lines = body_lines(diff);
    let heading_face = s.style.faces().file_heading;
    let (style, hunk_map, body_snapshot) = (s.style.clone(), s.hunk_map, Arc::clone(snapshot));
    w.section_with(spec, |w| {
        w.heading(&file_heading(diff), Some(heading_face));
        w.lazy(
            lines,
            Arc::new(move |w: &mut SectionWriter| {
                file_body(w, &style, hunk_map, &body_snapshot, change, file)
            }),
        );
    });
}

pub(crate) fn body_lines(diff: &FileDiff) -> usize {
    let pseudo = usize::from(diff.modes_text().is_some()) + usize::from(diff.rename_text().is_some());
    pseudo * 2 + diff.hunks.iter().map(|h| 1 + h.line_count(diff)).sum::<usize>()
}

fn file_body(
    w: &mut SectionWriter,
    style: &DiffStyle,
    hunk_map: KeymapId,
    snapshot: &Arc<RepoSnapshot>,
    change: Change,
    file: usize,
) {
    let Some(diff) = sections::diff_of(snapshot, change).and_then(|d| d.files.get(file)) else {
        return;
    };
    write_pseudo_hunks(w, style.hunk_heading_face(), hunk_map, diff, |part| {
        SectionData::item(snapshot, What::Hunk { change, file, part })
    });
    for (n, hunk) in diff.hunks.iter().enumerate() {
        let spec = SectionSpec::new("hunk", &hunk_identity(change, hunk))
            .keymap(hunk_map)
            .item(sections::DiffItem::item(
                What::Hunk {
                    change,
                    file,
                    part: HunkPart::Hunk(n),
                },
                style.paired(diff),
            ));
        w.section_with(spec, |w| style.hunk(w, diff, hunk));
    }
}

pub(crate) fn pseudo_hunks(
    w: &mut SectionWriter,
    style: &DiffStyle,
    hunk_map: KeymapId,
    diff: &FileDiff,
    item: impl Fn(HunkPart) -> ned_core::list::index::Item,
) {
    write_pseudo_hunks(w, style.hunk_heading_face(), hunk_map, diff, item);
}

fn write_pseudo_hunks(
    w: &mut SectionWriter,
    face: FaceId,
    hunk_map: KeymapId,
    diff: &FileDiff,
    item: impl Fn(HunkPart) -> ned_core::list::index::Item,
) {
    let pseudo = [
        (HunkPart::Modes, "modes", diff.modes_text()),
        (HunkPart::Rename, "rename", diff.rename_text()),
    ];
    for (part, value, text) in pseudo {
        let Some(text) = text else {
            continue;
        };
        let text = String::from_utf8_lossy(text);
        let mut lines = text.lines();
        let spec = SectionSpec::new("hunk", value).keymap(hunk_map).item(item(part));
        w.section_with(spec, |w| {
            w.heading(lines.next().unwrap_or(""), Some(face));
            for line in lines {
                w.line(line, Some(face));
            }
        });
    }
}

/// Use the side unchanged by staging so point and folds survive staging an earlier hunk.
fn hunk_identity(change: Change, hunk: &ned_git::parse::diff::Hunk) -> String {
    match change {
        Change::Staged => format!("-{}", hunk.old.0),
        Change::Unstaged | Change::Untracked => format!("+{}", hunk.new.0),
    }
}

#[derive(Clone)]
struct StashRows {
    entries: Arc<Vec<StashEntry>>,
    sequence: Arc<Option<Sequence>>,
    dropped: u64,
}

pub struct StatusView {
    sections: Sections,
    state: Arc<StatusState>,
}

struct LogCount {
    head: String,
    upstream: String,
    rows: StatusLog,
    count: String,
}

/// The status view's diff layouts share the initial file list and cached rows across renders.
#[derive(Default)]
struct StatusState {
    margin: ListMargin,
    /// Saved folds take precedence over this initial choice.
    first_list: OnceLock<Option<Change>>,
    /// While sequence or status is pending, reuse the label only for the same stopped commit.
    stopped: Mutex<Option<(String, &'static str, FaceId)>>,
    stashes: Mutex<Option<StashRows>>,
    unmerged_count: Mutex<Option<LogCount>>,
    unpulled_count: Mutex<Option<LogCount>>,
}

impl StatusState {
    fn log_count(&self, snapshot: &RepoSnapshot, scope: Option<Scopes>, log: &StatusLog) -> Option<String> {
        let shown = log.entries.len();
        if shown < StatusLog::LIMIT {
            return Some(shown.to_string());
        }
        // Only the upstream ranges have an independent total.
        let Some(scope) = scope else {
            return Some(format!("{shown}+"));
        };
        let outgoing = scope == Scopes::LOCAL_COMMITS;
        let mut last = if outgoing {
            self.unmerged_count.lock()
        } else {
            self.unpulled_count.lock()
        };
        // The first 256 commits can stay identical when the other end of the range moves.
        let range = snapshot
            .head
            .oid
            .as_ref()
            .zip(snapshot.refs.upstream.as_ref())
            .filter(|(head, upstream)| {
                snapshot.rows_ready(Scopes::HEAD | Scopes::HEADER_REFS)
                    && !head.is_empty()
                    && !upstream.oid.is_empty()
                    && upstream.name == log.target
            });
        let inputs = Scopes::STATUS | scope;
        if snapshot.pending.contains(Scopes::STATUS) || !snapshot.rows_ready(inputs) {
            if let (Some((head, upstream)), Some(previous)) = (range, last.as_ref())
                && previous.head == *head
                && previous.upstream == upstream.oid
                && previous.rows == *log
            {
                return Some(previous.count.clone());
            }
            return snapshot
                .failed_reads()
                .intersects(inputs)
                .then(|| format!("{shown}+"));
        }
        let count = snapshot
            .status
            .branch
            .ahead_behind
            .map(|(ahead, behind)| if outgoing { ahead } else { behind })
            .filter(|&total| total as usize >= shown)
            .map_or_else(|| format!("{shown}+"), |total| total.to_string());
        *last = range.map(|(head, upstream)| LogCount {
            head: head.clone(),
            upstream: upstream.oid.clone(),
            rows: log.clone(),
            count: count.clone(),
        });
        Some(count)
    }
}

impl StatusView {
    pub fn new(sections: Sections) -> StatusView {
        StatusView {
            sections,
            state: Arc::default(),
        }
    }

    fn logs(&self, w: &mut SectionWriter, snapshot: &Arc<RepoSnapshot>, margin: Option<AuthorDate<'_>>) {
        let s = &self.sections;
        let logs = &snapshot.logs;
        let lists = [
            ("unpushed", "@{push}..", "Unpushed to", None, &logs.unpushed),
            (
                "unpushed",
                "@{upstream}..",
                "Unmerged into",
                Some(Scopes::LOCAL_COMMITS),
                &logs.unmerged,
            ),
            ("recent", "HEAD~10..HEAD", "Recent commits", None, &logs.recent),
            (
                "unpulled",
                "..@{push}",
                "Unpulled from",
                None,
                &logs.unpulled_push,
            ),
            (
                "unpulled",
                "..@{upstream}",
                "Unpulled from",
                Some(Scopes::UPSTREAM_IN),
                &logs.unpulled,
            ),
        ];
        for (ty, value, label, scope, log) in lists {
            if log.entries.is_empty() {
                continue;
            }
            let spec = SectionSpec::new(ty, value).hidden(ty != "recent");
            // An emptied unpushed list gives way to the unpulled one and back.
            let spec = match ty {
                "unpushed" => spec.related("unpulled"),
                "unpulled" => spec.related("unpushed"),
                _ => spec,
            };
            w.section_with(spec, |w| {
                if ty == "recent" {
                    w.heading(label, Some(s.faces.heading));
                } else {
                    let title = format!("{label} {}", log.target);
                    if let Some(count) = self.state.log_count(snapshot, scope, log) {
                        sections::counted_heading(w, &s.faces, &title, count);
                    } else {
                        w.heading(&title, Some(s.faces.heading));
                    }
                }
                for entry in log.entries.iter() {
                    s.commit(w, snapshot, entry, margin);
                }
                w.line("", None);
            });
        }
    }

    fn first_list(&self, snapshot: &RepoSnapshot) -> Option<Change> {
        if let Some(first) = self.state.first_list.get() {
            return *first;
        }
        match initial_file_list(snapshot) {
            Poll::Pending => None,
            Poll::Ready(first) => *self.state.first_list.get_or_init(|| first),
        }
    }

    fn stopped_label(&self, snapshot: &RepoSnapshot) -> Option<(&'static str, FaceId)> {
        let mut last = self.state.stopped.lock();
        let Some(oid) = snapshot.sequence.iter().find_map(|s| s.stopped.as_deref()) else {
            *last = None;
            return None;
        };
        if snapshot.rows_ready(Scopes::SEQUENCE | Scopes::STATUS) {
            let faces = self.sections.faces();
            let (kind, face) = if snapshot.status.unmerged().next().is_some() {
                ("join", faces.warning)
            } else if snapshot
                .status
                .entries
                .iter()
                .any(|e| e.change != FileChange::Untracked)
            {
                ("work", faces.warning)
            } else {
                ("gone", faces.error)
            };
            *last = Some((oid.to_owned(), kind, face));
        }
        last.as_ref()
            .filter(|(id, ..)| id == oid)
            .map(|&(_, kind, face)| (kind, face))
    }

    fn stash_rows(&self, snapshot: &RepoSnapshot) -> Option<StashRows> {
        let mut last = self.state.stashes.lock();
        if snapshot.rows_ready(Scopes::STASHES | Scopes::SEQUENCE) {
            *last = Some(StashRows {
                entries: Arc::clone(&snapshot.stashes),
                sequence: Arc::clone(&snapshot.sequence),
                dropped: snapshot.stash_drop,
            });
        } else if let Some(rows) = last.as_mut()
            && snapshot.stash_drop > rows.dropped
        {
            // A confirmed drop removes a known entry without changing the autostash.
            rows.entries = Arc::clone(&snapshot.stashes);
            rows.dropped = snapshot.stash_drop;
        }
        last.clone()
    }
}

/// Wait for the first live list in display order, including the early untracked preview.
pub(crate) fn initial_file_list(snapshot: &RepoSnapshot) -> Poll<Option<Change>> {
    let settled = |scope| snapshot.rows_ready(scope) || snapshot.failed_reads().contains(scope);
    for (change, nonempty, known) in [
        (
            Change::Untracked,
            snapshot.status.untracked().next().is_some(),
            snapshot.untracked_ready || settled(Scopes::STATUS),
        ),
        (
            Change::Unstaged,
            !snapshot.unstaged.is_empty(),
            settled(Scopes::UNSTAGED),
        ),
        (
            Change::Staged,
            !snapshot.staged.is_empty(),
            settled(Scopes::STAGED),
        ),
    ] {
        if nonempty {
            return Poll::Ready(Some(change));
        }
        if !known {
            return Poll::Pending;
        }
    }
    Poll::Ready(None)
}

impl GitView for StatusView {
    fn mode(&self) -> &str {
        STATUS_MODE
    }

    fn margin(&self, ed: &Editor) -> Option<&Mutex<Margin>> {
        self.state.margin.settings(ed)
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
        Scopes::STATUS_BUFFER
    }

    fn build(
        &self,
        _repo: &RepoHandle,
        snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError> {
        let s = &self.sections;
        let first_list = self.first_list(snapshot);
        s.error(w, snapshot);
        s.headers(w, snapshot);
        let ready = snapshot.answered;
        if ready.contains(Scopes::SEQUENCE) {
            s.sequence(w, snapshot, self.stopped_label(snapshot));
            s.bisect.write(w, s.faces(), snapshot);
        }
        if snapshot.untracked_ready || ready.contains(Scopes::STATUS) {
            s.untracked(w, snapshot, first_list != Some(Change::Untracked));
        }
        for (scope, change) in [
            (Scopes::UNSTAGED, Change::Unstaged),
            (Scopes::STAGED, Change::Staged),
        ] {
            if ready.contains(scope) {
                s.changes(w, snapshot, change, first_list != Some(change));
            }
        }
        crate::submodule::modules_section(s, w, snapshot);
        let margin = self.state.margin.rows();
        if let Some(rows) = self.stash_rows(snapshot) {
            if !Arc::ptr_eq(&rows.entries, &snapshot.stashes) {
                // Marked stash commands look up the displayed selectors in the document data.
                let mut shown = (**snapshot).clone();
                shown.stashes = Arc::clone(&rows.entries);
                w.data(Arc::new(shown));
            }
            s.stashes(w, snapshot, &rows, margin);
        }
        self.logs(w, snapshot, margin);
        Ok(())
    }
}

pub fn repo_name(repo: &RepoHandle) -> String {
    let worktree = &repo.paths().worktree;
    worktree
        .file_name()
        .map_or_else(|| worktree.to_string_lossy(), |n| n.to_string_lossy())
        .into_owned()
}

pub async fn open_status(core: AsyncCx, repo: RepoHandle, refresh: bool) -> Result<BufferId, CmdError> {
    open_status_if(core, repo, refresh, |_| true).await
}

/// As [`open_status`], but the buffer stays hidden when `wanted` says no once it is ready.
pub async fn open_status_if(
    core: AsyncCx,
    repo: RepoHandle,
    refresh: bool,
    wanted: impl FnOnce(&mut Editor) -> bool,
) -> Result<BufferId, CmdError> {
    visit_status(core, repo, refresh, |ed| wanted(ed).then_some(Visit::Here)).await
}

pub(crate) async fn visit_status(
    core: AsyncCx,
    repo: RepoHandle,
    refresh: bool,
    visit: impl FnOnce(&mut Editor) -> Option<Visit>,
) -> Result<BufferId, CmdError> {
    let (b, prepare) = core.update(|cx| -> Result<_, CmdError> {
        let found = sections::find_view(cx.editor(), &repo, STATUS_MODE);
        if !refresh
            && (found.is_some_and(|b| sections::is_shown(cx.editor(), b))
                || ned_git::remote::is_remote(&repo.paths().worktree))
        {
            sections::rescan(&repo, Scopes::STATUS_BUFFER);
        }
        if let Some(b) = found {
            let prepared = cx
                .editor()
                .buffers
                .get(b)
                .is_some_and(|buffer| buffer.ext.get::<ned_core::section::SectionState>().is_some());
            return Ok((b, !prepared));
        }
        let view = Arc::new(StatusView::new(Sections::new(cx.editor(), &repo)?));
        let b = sections::view_buffer(cx, &repo, &repo_name(&repo), view.clone())?;
        let snapshot = repo.snapshot().for_display();
        if snapshot.answered == Scopes::HEAD && !snapshot.untracked_ready {
            // Show the known head before switching windows, without waiting for the other reads.
            let vis = ned_core::section::visibility::snapshot(cx.editor(), b);
            let mut w = SectionWriter::with_visibility(vis);
            w.data(snapshot.clone()).stamp_with(SectionData::stamp);
            view.build(&repo, &snapshot, &mut w)?;
            ned_core::section::render_inline(cx, b, w.finish())
                .map_err(|_| CmdError::user("Cannot show the git status buffer"))?;
            return Ok((b, false));
        }
        Ok((b, true))
    })??;
    if refresh {
        crate::process_buffer::refresh_from_user(&core, &repo, Scopes::STATUS_BUFFER);
    }
    // Prepare large live lists while the previous window contents are still visible.
    let _interest = prepare.then(|| repo.interest(Scopes::STATUS_BUFFER));
    if prepare {
        ned_core::list::provider::refresh(&core, b, ned_core::buffer::Refresh::Shown).await?;
    }
    core.update(|cx| {
        let Some(how) = visit(cx.editor()) else {
            return Ok(b);
        };
        if how == Visit::Here {
            sections::show(cx, b)?;
        } else {
            sections::show_other(cx, b, how == Visit::Other)?;
        }
        if prepare {
            sections::place_initial(cx.editor(), b);
        }
        Ok(b)
    })?
}

async fn status_dwim(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    status_here(core, inv, false).await
}

async fn status(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    core.read(|r| crate::process_buffer::require_idle(r.editor(), inv.buffer))??;
    status_here(core, inv, true).await
}

async fn status_here(core: AsyncCx, inv: Invocation, refresh: bool) -> CmdResult {
    {
        // Discovery on an SSH host and rendering a large listing happen before the status window exists.
        let _opening = ned_core::redisplay::modeline::RunningActivity::begin(
            &core,
            "git-status",
            "Opening git status".to_owned(),
        )?;
        if let Some(repo) = here(&core, &inv).await? {
            return show_status(core, &inv, repo, refresh).await;
        }
    }
    let repo = choose(&core, &inv).await?;
    show_status(core, &inv, repo, true).await
}

async fn show_status(core: AsyncCx, inv: &Invocation, repo: RepoHandle, refresh: bool) -> CmdResult {
    let mut selected = false;
    let b = open_status_if(core.clone(), repo, refresh, |ed| {
        selected = ed.focused_frame() == Some(inv.frame)
            && ops::selected(ed, inv.frame) == Some(inv.view)
            && ed.views.get(inv.view).is_some_and(|v| v.buffer == inv.buffer);
        selected
    })
    .await?;
    if selected {
        return Ok(());
    }
    // The user moved on. Keep the new selection and only replace the original file.
    core.update(|cx| {
        let ed = cx.editor();
        let tab = ed.frames.get(inv.frame).and_then(|f| f.tab());
        if ed.focused_frame() == Some(inv.frame)
            && tab.is_some_and(|t| t.root.contains(inv.view))
            && ed
                .views
                .get(inv.view)
                .is_some_and(|v| v.buffer == inv.buffer && v.dedicated == Dedication::None)
            && display_rule::matching(ed, b).is_none_or(|(action, _)| action == DisplayAction::Same)
        {
            sections::save_window_configuration(ed, b);
            ops::show(ed, inv.view, b)?;
            sections::place_initial(ed, b);
        } else if let Some(buffer) = ed.buffers.get(b) {
            ed.message_literal(format!("Git status is in buffer {}", buffer.name()));
        }
        Ok(())
    })?
}

/// `None` means the buffer is outside a repository.
pub(crate) async fn here(core: &AsyncCx, inv: &Invocation) -> Result<Option<RepoHandle>, CmdError> {
    if let Some(repo) =
        core.read(|r| sections::ui_buffer(r.editor(), inv.buffer).map(|m| m.repo().clone()))?
    {
        return Ok(Some(repo));
    }
    let dir = core.read(|r| {
        let ed = r.editor();
        crate::revision::blob_worktree(ed, inv.buffer)
            .map(Path::to_path_buf)
            .or_else(|| buffer_dir(ed, inv))
    })?;
    let Some(dir) = dir else {
        return Ok(None);
    };
    match sections::open_repo(core, &dir).await {
        Ok(repo) => Ok(Some(repo)),
        Err(GitError::NotARepository(_)) => Ok(None),
        Err(err) => Err(git_error(err)),
    }
}

async fn choose(core: &AsyncCx, inv: &Invocation) -> Result<RepoHandle, CmdError> {
    let spec = ArgSpec::File {
        prompt: Arc::from("Repository: "),
        must_exist: true,
        dir_only: true,
    };
    let ArgValue::Path(dir) = ask(core, Asker::of(inv), &spec, None).await? else {
        return Err(CmdError::user("No repository chosen"));
    };
    match sections::open_repo(core, &dir).await {
        Err(GitError::NotARepository(_)) => {
            // Discovery ignores bare roots. Check only the chosen directory, without trusting its config.
            use ned_platform::fs::FileKind;
            let paths = ["HEAD", "objects", "refs"].map(|name| dir.join(name));
            let stats = crate::safety::checked_stats(&*core.services().vfs, paths.into()).await?;
            if let [Ok(head), Ok(objects), Ok(refs)] = stats.as_slice()
                && head.kind == FileKind::File
                && objects.kind == FileKind::Dir
                && refs.kind == FileKind::Dir
            {
                return Err(git_error(GitError::Repository(
                    format!("{} is a bare repository", dir.display()).into(),
                )));
            }
            let question = ArgSpec::YesNo {
                prompt: Arc::from(format!("Create repository in {}? ", dir.display())),
            };
            if !matches!(
                ask(core, Asker::of(inv), &question, None).await?,
                ArgValue::Bool(true)
            ) {
                return Err(CmdError::user("Abort"));
            }
            init(core, &dir).await?;
            sections::open_repo(core, &dir).await.map_err(git_error)
        }
        opened => opened.map_err(git_error),
    }
}

async fn init(core: &AsyncCx, dir: &Path) -> CmdResult {
    let runner = core.update(sections::service)?.runner(dir);
    let inv = GitInvocation::new(Classes::REFS | Classes::CONFIG, ["init"]);
    runner
        .run(&inv, CancelToken::detached())
        .await
        .and_then(|out| out.checked("init"))
        .map(drop)
        .map_err(git_error)
}

pub(crate) fn is_status_mode(mode: &str) -> bool {
    matches!(mode, STATUS_MODE | crate::staging::STAGING_MODE)
}

/// Keep status up to date even when the saved file hides the status buffer.
fn file_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let Some(file) = ed.buffers.get(*b).and_then(|b| b.file.as_ref()) else {
        return Ok(Value::Nil);
    };
    let path = file.canonical.as_ref().unwrap_or(&file.path);
    if let Some((repo, relative)) = sections::containing_repo(ed, path)
        && !relative.starts_with(".git")
        && sections::buffers_of(ed, &repo)
            .into_iter()
            .any(|b| sections::ui_buffer(ed, b).is_some_and(|buffer| is_status_mode(buffer.view().mode())))
    {
        if matches!(args.get(1), Some(Value::Bool(true))) {
            repo.file_reloaded(&relative);
        } else if let Ok(name) = ned_git::blobs::repo_path(&relative) {
            repo.refresh_file(name);
        }
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    status_look::install(reg)?;
    let git = ned_core::mode::named(reg.editor(), GIT_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the git-page mode is not defined")))?;
    let owner = reg.unit();
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Git")),
        ..mode_def(STATUS_MODE, git, owner, "The status of a git repository.")
    })?;
    for kind in [
        EventKind::BufferSaved,
        EventKind::Feature(ned_core::files::revert::REVERTED.into()),
    ] {
        reg.on(Subscription {
            id: Default::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(file_changed)),
            owner,
        });
    }
    let commands: [(&str, &str, AsyncRun); 2] = [
        (
            "git.status_dwim",
            "Show the status of the current repository at once, refreshing it when it was on screen \
             already.\n\n\\[git.status], or \\[git.refresh] in the buffer, reads the repository again.",
            |core, inv, args| Box::pin(status_dwim(core, inv, args)),
        ),
        (
            "git.status",
            "Show and refresh the status of the current repository, or of one asked for.\n\n\
             The host running the command needs Git 2.39 or later.",
            |core, inv, args| Box::pin(status(core, inv, args)),
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_logs_use_only_their_own_upstream_count() {
        let mut snapshot = RepoSnapshot::default();
        snapshot.answered = Scopes::STATUS_BUFFER;
        Arc::make_mut(&mut snapshot.head).oid = Some("local".into());
        Arc::make_mut(&mut snapshot.refs).upstream = Some(ned_git::repo::snapshot::HeaderRef {
            name: "origin/main".into(),
            oid: "remote".into(),
            ..Default::default()
        });
        Arc::make_mut(&mut snapshot.status).branch.ahead_behind = Some((256, 600));
        let state = StatusState::default();
        let mut log = StatusLog {
            target: "origin/main".to_owned(),
            entries: Arc::new(vec![LogEntry::default(); 255]),
        };
        let incoming = Some(Scopes::UPSTREAM_IN);
        assert_eq!(state.log_count(&snapshot, incoming, &log).as_deref(), Some("255"));
        Arc::make_mut(&mut log.entries).push(LogEntry::default());
        snapshot.pending = Scopes::STATUS;
        assert_eq!(state.log_count(&snapshot, incoming, &log), None);
        snapshot.pending = Scopes::empty();
        assert_eq!(state.log_count(&snapshot, incoming, &log).as_deref(), Some("600"));
        assert_eq!(
            state
                .log_count(&snapshot, Some(Scopes::LOCAL_COMMITS), &log)
                .as_deref(),
            Some("256")
        );
        assert_eq!(state.log_count(&snapshot, None, &log).as_deref(), Some("256+"));
        snapshot.pending = Scopes::STATUS;
        assert_eq!(state.log_count(&snapshot, incoming, &log).as_deref(), Some("600"));
        Arc::make_mut(&mut snapshot.head).oid = Some("advanced".into());
        assert_eq!(state.log_count(&snapshot, incoming, &log), None);
        Arc::make_mut(&mut snapshot.head).oid = Some("local".into());
        snapshot.pending |= Scopes::HEADER_REFS;
        assert_eq!(state.log_count(&snapshot, incoming, &log), None);
        snapshot.pending = Scopes::STATUS;
        let original = Arc::clone(&snapshot.refs);
        Arc::make_mut(&mut snapshot.refs).upstream = Some(ned_git::repo::snapshot::HeaderRef {
            name: log.target.clone(),
            oid: "moved".into(),
            ..Default::default()
        });
        assert_eq!(state.log_count(&snapshot, incoming, &log), None);
        snapshot.refs = original;
        Arc::make_mut(&mut log.entries)[0].oid = "changed".to_owned();
        assert_eq!(state.log_count(&snapshot, incoming, &log), None);
    }
}
