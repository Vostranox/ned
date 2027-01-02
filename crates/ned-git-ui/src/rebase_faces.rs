// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Interactive rebase highlighting. Unless forced, a match applies only if its entire range is unpainted.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, FaceId};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::{ColorRef, FaceSpec, Weight};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Handle, Value};
use ned_core::{CmdError, Cx, Editor};
use ned_text::{Decoration, Text};
use smallvec::SmallVec;

use crate::rebase::REBASE_MODE;

const NAMESPACE: &str = "git-rebase";

const COMMIT: [&str; 16] = [
    "d", "drop", "e", "edit", "f", "fixup", "f -C", "fixup -C", "f -c", "fixup -c", "p", "pick", "r",
    "reword", "s", "squash",
];

const LABEL: [&str; 6] = ["l", "label", "t", "reset", "u", "update-ref"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Action,
    Hash,
    Description,
    Label,
    Branch,
    Comment,
    Killed,
    Keyword,
    Squash,
    CommentHash,
    CommentHeading,
}

struct Paint(Vec<Option<Role>>);

impl Paint {
    fn put(&mut self, range: Range<usize>, role: Role, force: bool) {
        let cells = &mut self.0[range];
        if force || cells.iter().all(Option::is_none) {
            cells.fill(Some(role));
        }
    }

    fn runs(self) -> Vec<(Range<usize>, Role)> {
        let mut runs: Vec<(Range<usize>, Role)> = Vec::new();
        for (at, role) in self.0.into_iter().enumerate() {
            let Some(role) = role else {
                continue;
            };
            match runs.last_mut() {
                Some((range, last)) if range.end == at && *last == role => range.end = at + 1,
                _ => runs.push((at..at + 1, role)),
            }
        }
        runs
    }
}

/// A line of the shape `ACTION TARGET[ [# ]DESCRIPTION]` (a commit's or a label's).
#[derive(Debug)]
struct Groups {
    action: Range<usize>,
    target: Range<usize>,
    /// `# ` before the description.
    mark: Option<Range<usize>>,
    description: Option<Range<usize>>,
}

fn word_end(line: &str, from: usize) -> Option<usize> {
    let end = line[from..].find(' ').map_or(line.len(), |k| from + k);
    (end > from).then_some(end)
}

fn tail(line: &str, end: usize) -> (Option<Range<usize>>, Option<Range<usize>>) {
    if !line[end..].starts_with(' ') {
        return (None, None);
    }
    let from = end + 1;
    if line[from..].starts_with("# ") {
        (Some(from..from + 2), Some(from + 2..line.len()))
    } else {
        (None, Some(from..line.len()))
    }
}

/// Prefer the longest matching action.
/// In `fixup -C HASH`, `-C` belongs to the action so the next word is the hash.
fn groups(line: &str, at: usize, actions: &[&str]) -> Option<Groups> {
    let rest = &line[at..];
    let mut fits: Vec<&str> = actions
        .iter()
        .copied()
        .filter(|a| rest.strip_prefix(a).is_some_and(|after| after.starts_with(' ')))
        .collect();
    fits.sort_by_key(|a| std::cmp::Reverse(a.len()));
    fits.into_iter().find_map(|action| {
        let start = at + action.len() + 1;
        let end = word_end(line, start)?;
        let (mark, description) = tail(line, end);
        Some(Groups {
            action: at..at + action.len(),
            target: start..end,
            mark,
            description,
        })
    })
}

#[derive(Debug)]
struct MergeOption {
    flag: Range<usize>,
    hash: Range<usize>,
}

/// `line` as a merge line: `m|merge [-c|-C HASH ]LABEL[ [# ]DESCRIPTION]`, with its option.
fn merge_groups(line: &str) -> Option<(Groups, Option<MergeOption>)> {
    let action = ["merge", "m"]
        .into_iter()
        .find(|a| line.strip_prefix(a).is_some_and(|after| after.starts_with(' ')))?;
    let start = action.len() + 1;
    let with_option = (|| {
        let flag = line[start..].starts_with("-c ") || line[start..].starts_with("-C ");
        if !flag {
            return None;
        }
        let hash_end = word_end(line, start + 3)?;
        line[hash_end..].starts_with(' ').then_some(())?;
        let end = word_end(line, hash_end + 1)?;
        Some((start..start + 2, start + 3..hash_end, hash_end + 1..end))
    })();
    let (option, target) = match with_option {
        Some((flag, hash, target)) => (Some(MergeOption { flag, hash }), target),
        None => (None, start..word_end(line, start)?),
    };
    let (mark, description) = tail(line, target.end);
    Some((
        Groups {
            action: 0..action.len(),
            target,
            mark,
            description,
        },
        option,
    ))
}

pub(super) fn target(line: &str) -> Option<Range<usize>> {
    merge_groups(line)
        .map(|(g, _)| g.target)
        .or_else(|| groups(line, 0, &LABEL).map(|g| g.target))
}

pub(super) fn merge_flag(line: &str) -> Option<Range<usize>> {
    Some(merge_groups(line)?.1?.flag)
}

fn paint_groups(paint: &mut Paint, g: &Groups, target: Role) {
    paint.put(g.action.clone(), Role::Action, false);
    paint.put(g.target.clone(), target, false);
    if let Some(mark) = &g.mark {
        paint.put(mark.clone(), Role::Comment, false);
    }
    if let Some(description) = &g.description {
        paint.put(description.clone(), Role::Description, false);
    }
}

/// The runs of `[…]` in `line` (`\[[^[]*\]`): from each `[`, to the last `]` before the next `[`.
fn bracketed(line: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(k) = line[from..].find('[') {
        let open = from + k;
        let stop = line[open + 1..].find('[').map_or(line.len(), |k| open + 1 + k);
        match line[open + 1..stop].rfind(']') {
            Some(close) => {
                let end = open + 1 + close + 1;
                found.push(open..end);
                from = end;
            }
            None => from = open + 1,
        }
    }
    found
}

/// The faces of todo line `line` (without its line break): byte ranges and their roles.
fn line_faces(line: &str, prefix: &str) -> Vec<(Range<usize>, Role)> {
    let mut paint = Paint(vec![None; line.len()]);
    if let Some(g) = groups(line, 0, &COMMIT) {
        paint_groups(&mut paint, &g, Role::Hash);
    }
    if let Some(action) = ["exec", "x"]
        .into_iter()
        .find(|a| line.strip_prefix(a).is_some_and(|after| after.starts_with(' ')))
    {
        paint.put(0..action.len(), Role::Action, false);
        paint.put(action.len() + 1..line.len(), Role::Description, false);
    }
    if let Some(action) = ["break", "b", "noop"].into_iter().find(|a| {
        line.strip_prefix(a)
            .is_some_and(|after| after.trim_start_matches(' ').is_empty())
    }) {
        paint.put(0..action.len(), Role::Action, false);
    }
    if let Some(g) = groups(line, 0, &LABEL) {
        paint_groups(&mut paint, &g, Role::Label);
    }
    if let Some((g, option)) = merge_groups(line) {
        paint.put(g.action.clone(), Role::Action, false);
        if let Some(MergeOption { flag, hash }) = option {
            paint.put(flag, Role::Action, false);
            paint.put(hash, Role::Hash, true);
        }
        paint.put(g.target.clone(), Role::Branch, false);
        if let Some(mark) = &g.mark {
            paint.put(mark.clone(), Role::Comment, false);
        }
        if let Some(description) = &g.description {
            paint.put(description.clone(), Role::Description, false);
        }
    }
    if let Some(name) = line.strip_prefix("# Branch ") {
        paint.put(line.len() - name.len()..line.len(), Role::Branch, true);
    }
    if line.starts_with("drop ") && line.len() > 5 {
        paint.put(5..line.len(), Role::Killed, true);
    }
    if let Some(rest) = line.strip_prefix(prefix) {
        let at = line.len() - rest.trim_start_matches(' ').len();
        if let Some(g) = groups(line, at, &COMMIT) {
            let end = g.description.map_or(g.target.end, |d| d.end);
            paint.put(0..end, Role::Killed, true);
        }
        paint.put(0..line.len(), Role::Comment, false);
    }
    for range in bracketed(line) {
        paint.put(range, Role::Keyword, true);
    }
    for word in ["fixup!", "squash!", "amend!"] {
        for (at, _) in line.match_indices(word) {
            paint.put(at..at + word.len(), Role::Squash, true);
        }
    }
    if let Some(rest) = line.strip_prefix("# Rebase ") {
        let start = line.len() - rest.len();
        let upstream_end = rest.find(' ').map_or(line.len(), |k| start + k);
        if let Some(onto) = line[upstream_end..].strip_prefix(" onto ") {
            let onto_start = line.len() - onto.len();
            let onto_end = onto.find(' ').map_or(line.len(), |k| onto_start + k);
            paint.put(start..upstream_end, Role::CommentHash, true);
            paint.put(onto_start..onto_end, Role::CommentHash, true);
        }
    }
    if line.starts_with("# Commands:") {
        paint.put(2..11, Role::CommentHeading, true);
    }
    paint.runs()
}

#[derive(Clone, Copy, Debug)]
struct TodoFaces {
    action: FaceId,
    hash: FaceId,
    description: FaceId,
    label: FaceId,
    branch: FaceId,
    comment: FaceId,
    killed: FaceId,
    keyword: FaceId,
    squash: FaceId,
    comment_hash: FaceId,
    comment_heading: FaceId,
}

impl TodoFaces {
    fn of(&self, role: Role) -> FaceId {
        match role {
            Role::Action => self.action,
            Role::Hash => self.hash,
            Role::Description => self.description,
            Role::Label => self.label,
            Role::Branch => self.branch,
            Role::Comment => self.comment,
            Role::Killed => self.killed,
            Role::Keyword => self.keyword,
            Role::Squash => self.squash,
            Role::CommentHash => self.comment_hash,
            Role::CommentHeading => self.comment_heading,
        }
    }
}

fn fontify(text: &Text, faces: &TodoFaces) -> Vec<Decoration> {
    let mut decos = Vec::new();
    let prefix = crate::rebase::comment_prefix(text);
    for line in 0..text.line_count() {
        let range = text.line_range(line);
        let content = text.slice(range.clone()).to_cow();
        let content = content.strip_suffix('\n').unwrap_or(&content);
        let content = content.strip_suffix('\r').unwrap_or(content);
        decos.extend(line_faces(content, &prefix).into_iter().map(|(r, role)| {
            Decoration::highlight(range.start + r.start..range.start + r.end, faces.of(role))
        }));
    }
    decos
}

fn refresh(ed: &mut Editor, b: BufferId) {
    let (Some(ns), Some(faces)) = (
        ed.reg.namespaces.id(NAMESPACE),
        ed.ext.get::<TodoFaces>().copied(),
    ) else {
        return;
    };
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let text = buffer.text().clone();
    buffer.derived().decor.replace(ns, None, fontify(&text, &faces));
}

pub(crate) fn fontify_buffer(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        refresh(cx.editor(), *b);
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let mut face = |name: &str, spec: FaceSpec| match reg.editor().reg.faces.id(name) {
        Some(id) => id,
        None => reg.face(name, spec),
    };
    let fg = |colour: &str| FaceSpec {
        fg: Some(ColorRef::Palette(Arc::from(colour))),
        ..FaceSpec::default()
    };
    let inherit = |parent: FaceId, spec: FaceSpec| FaceSpec {
        inherit: SmallVec::from_slice(&[parent]),
        ..spec
    };
    let keyword_face = face("syntax-keyword", fg("yellow"));
    let comment = face("syntax-comment", fg("orange"));
    let warning = face("syntax-warning", fg("red"));
    let string = face("syntax-string", fg("green"));
    let magit_hash = face("git-hash", fg("accent"));
    let refname = face("git-refname", fg("orange"));
    let hash = face("git-rebase-hash", inherit(magit_hash, FaceSpec::default()));
    let strike = FaceSpec {
        strike: Some(ColorRef::Palette(Arc::from(ned_core::face::spec::FOREGROUND))),
        ..FaceSpec::default()
    };
    let faces = TodoFaces {
        action: face("git-rebase-action", inherit(keyword_face, FaceSpec::default())),
        hash,
        description: face("git-rebase-description", FaceSpec::default()),
        label: face("git-rebase-label", inherit(refname, FaceSpec::default())),
        branch: face("git-branch-local", fg("accent")),
        comment,
        killed: face("git-rebase-killed-action", inherit(comment, strike)),
        keyword: face("git-keyword", inherit(string, FaceSpec::default())),
        squash: face("git-keyword-squash", inherit(warning, FaceSpec::default())),
        comment_hash: face(
            "git-rebase-comment-hash",
            inherit(
                hash,
                FaceSpec {
                    weight: Some(Weight(700)),
                    ..FaceSpec::default()
                },
            ),
        ),
        comment_heading: face(
            "git-rebase-comment-heading",
            inherit(keyword_face, FaceSpec::default()),
        ),
    };
    reg.extension(faces);
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferChanged,
        priority: 0,
        scope: Scope::ModeNamed(Arc::from(REBASE_MODE)),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(fontify_buffer)),
        owner: reg.unit(),
    });
    Ok(())
}
