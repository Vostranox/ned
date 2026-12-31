// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A review decides on each text hunk, rename and mode change. Binary and empty files are
//! decided as a whole. Content keys let a fresh diff keep decisions for changes it still shows.

use std::hash::{Hash as _, Hasher as _};
use std::ops::Range;
use std::sync::Arc;

use ned_base::{Merge, Pos, Version};
use ned_git::eol::Clean;
use ned_git::gutter::GutterHunk;
use ned_git::parse::diff::{DiffSet, FileDiff, FileStatus, Hunk, LineKind};
use ned_git::parse::quoted_path::RepoPath;
use ned_git_ui::sections::HunkPart;
use ned_text::{Assoc, ChangeLog, ChangeSet, Edit, Eol, Text};
use rustc_hash::{FxHashMap, FxHasher};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Decision {
    #[default]
    Pending,
    Kept,
    Rejected,
}

impl Decision {
    pub fn name(self) -> &'static str {
        match self {
            Decision::Pending => "pending",
            Decision::Kept => "kept",
            Decision::Rejected => "rejected",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Unit {
    pub file: usize,
    /// The change, or `None` for a whole file. Headings stand for all the file's units.
    pub part: Option<HunkPart>,
}

impl Unit {
    fn new(file: usize, part: HunkPart) -> Self {
        Self {
            file,
            part: Some(part),
        }
    }

    pub(super) fn hunk(file: usize, index: usize) -> Self {
        Self::new(file, HunkPart::Hunk(index))
    }

    pub(super) fn hunk_index(self) -> Option<usize> {
        match self.part {
            Some(HunkPart::Hunk(i)) => Some(i),
            _ => None,
        }
    }

    pub(super) fn is_metadata(self) -> bool {
        matches!(self.part, Some(HunkPart::Rename | HunkPart::Modes))
    }
}

/// A unit's identity across diffs of the same base. Equal changes at different places have separate keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UnitKey(u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideLine {
    /// Includes any CR but excludes the LF.
    pub text: String,
    pub newline: bool,
}

pub(super) fn metadata(file: &FileDiff) -> impl Iterator<Item = HunkPart> {
    [
        (!file.binary && file.rename_text().is_some()).then_some(HunkPart::Rename),
        (!file.binary && file.modes_text().is_some()).then_some(HunkPart::Modes),
    ]
    .into_iter()
    .flatten()
}

pub fn units(diff: &DiffSet) -> Vec<Unit> {
    let mut all = Vec::new();
    for (file, f) in diff.files.iter().enumerate() {
        let start = all.len();
        all.extend(metadata(f).map(|part| Unit::new(file, part)));
        all.extend((0..f.hunks.len()).map(|i| Unit::hunk(file, i)));
        if all.len() == start {
            all.push(Unit { file, part: None });
        }
    }
    all
}

/// The path and just the change being decided, so a text edit leaves a rename or mode decision intact.
pub fn key(diff: &DiffSet, unit: Unit) -> Option<UnitKey> {
    let file = diff.files.get(unit.file)?;
    let mut hasher = FxHasher::default();
    file.path.as_bytes().hash(&mut hasher);
    match unit.part {
        Some(HunkPart::Rename) => file.rename_text()?.hash(&mut hasher),
        Some(HunkPart::Modes) => file.modes_text()?.hash(&mut hasher),
        Some(HunkPart::Hunk(i)) => {
            let hunk = file.hunks.get(i)?;
            // The base stays fixed when a change above this hunk moves or disappears.
            hunk.old.hash(&mut hasher);
            file.hunk_body(hunk).hash(&mut hasher);
        }
        None => file.raw().as_ref().hash(&mut hasher),
    }
    Some(UnitKey(hasher.finish()))
}

/// Compute keys once on the CPU pool so a decision never has to hash a hunk on the core.
#[derive(Clone, Debug, Default)]
pub struct Keyed {
    pub diff: Arc<DiffSet>,
    units: Vec<Unit>,
    keys: FxHashMap<Unit, UnitKey>,
}

impl Keyed {
    pub fn new(diff: DiffSet) -> Keyed {
        let all = units(&diff);
        let keys = all.iter().filter_map(|&u| Some((u, key(&diff, u)?))).collect();
        Keyed {
            diff: Arc::new(diff),
            units: all,
            keys,
        }
    }

    /// Appends complete files. Unit keys include the file path, so a batch can
    /// compute its keys independently and only its file indices need shifting.
    pub(crate) fn append(&mut self, batch: Keyed) {
        let offset = self.diff.files.len();
        let shift = |u: Unit| Unit {
            file: u.file + offset,
            ..u
        };
        self.units.extend(batch.units.into_iter().map(shift));
        self.keys
            .extend(batch.keys.into_iter().map(|(u, k)| (shift(u), k)));
        Arc::make_mut(&mut self.diff).merge(Arc::unwrap_or_clone(batch.diff));
    }

    pub fn units(&self) -> &[Unit] {
        &self.units
    }

    pub fn key(&self, unit: Unit) -> Option<UnitKey> {
        self.keys.get(&unit).copied()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decisions(FxHashMap<UnitKey, Decision>);

impl Decisions {
    pub fn of(&self, keyed: &Keyed, unit: Unit) -> Decision {
        keyed.key(unit).map(|key| self.by_key(key)).unwrap_or_default()
    }

    pub(super) fn by_key(&self, key: UnitKey) -> Decision {
        self.0.get(&key).copied().unwrap_or_default()
    }

    pub fn set(&mut self, keyed: &Keyed, unit: Unit, decision: Decision) {
        if let Some(k) = keyed.key(unit) {
            self.set_key(k, decision);
        }
    }

    pub fn swap(&mut self, keyed: &Keyed, unit: Unit, decision: Decision) -> Option<Decision> {
        let k = keyed.key(unit)?;
        let was = self.0.get(&k).copied().unwrap_or_default();
        self.set_key(k, decision);
        Some(was)
    }

    fn set_key(&mut self, k: UnitKey, decision: Decision) {
        if decision == Decision::Pending {
            self.0.remove(&k);
        } else {
            self.0.insert(k, decision);
        }
    }

    pub(super) fn restored_name<'a>(&self, keyed: &'a Keyed, file: usize) -> Option<&'a RepoPath> {
        let diff = keyed.diff.files.get(file)?;
        let rename = Unit {
            file,
            part: (!diff.binary).then_some(HunkPart::Rename),
        };
        diff.orig
            .as_ref()
            .filter(|_| diff.status == FileStatus::Renamed && self.of(keyed, rename) == Decision::Rejected)
    }

    pub fn retain_in(&mut self, keyed: &Keyed) {
        if self.0.is_empty() {
            return;
        }
        let shown: rustc_hash::FxHashSet<_> = keyed.keys.values().copied().collect();
        self.0.retain(|k, _| shown.contains(k));
    }

    pub(super) fn retain_rejections(&mut self, keep: impl Fn(UnitKey) -> bool) {
        self.0
            .retain(|&key, decision| *decision != Decision::Rejected || keep(key));
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub pending: usize,
    pub kept: usize,
    pub rejected: usize,
}

impl Counts {
    pub fn total(&self) -> usize {
        self.pending + self.kept + self.rejected
    }
}

/// Returns (added lines, removed lines).
pub fn line_counts(file: &FileDiff) -> (usize, usize) {
    let mut counts = (0, 0);
    for hunk in &file.hunks {
        for line in file.hunk_lines(hunk) {
            match line.kind {
                LineKind::Added => counts.0 += 1,
                LineKind::Removed => counts.1 += 1,
                LineKind::Context | LineKind::NoNewline => {}
            }
        }
    }
    counts
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Old,
    New,
}

/// Both the lines to match and the lines to insert must survive the trip through a text buffer.
pub(super) fn text_hunk(file: &FileDiff, index: usize) -> Option<&Hunk> {
    let hunk = file.hunks.get(index)?;
    std::str::from_utf8(file.hunk_body(hunk)).ok()?;
    Some(hunk)
}

/// A visit removes the BOM and can put CRs back on save. Reverse changes to the
/// file form through Git so the reload also picks up the restored form.
pub(super) fn needs_checkout(file: &FileDiff, index: usize) -> bool {
    let Some(hunk) = text_hunk(file, index) else {
        return true;
    };
    let mut old_first = hunk.old.0 == 1;
    let mut new_first = hunk.new.0 == 1;
    let mut old_break = None;
    let mut new_break = None;
    let mut uniform = true;
    let mut lines = file.hunk_lines(hunk).peekable();
    while let Some(line) = lines.next() {
        let old = matches!(line.kind, LineKind::Context | LineKind::Removed);
        let new = matches!(line.kind, LineKind::Context | LineKind::Added);
        if (old && old_first || new && new_first) && line.code.starts_with(b"\xef\xbb\xbf") {
            return true;
        }
        old_first &= !old;
        new_first &= !new;
        if lines.peek().is_some_and(|next| next.kind == LineKind::NoNewline) {
            continue;
        }
        let crlf = line.code.ends_with(b"\r");
        if old {
            uniform &= *old_break.get_or_insert(crlf) == crlf;
        }
        if new {
            uniform &= *new_break.get_or_insert(crlf) == crlf;
        }
    }
    uniform && old_break.zip(new_break).is_some_and(|(old, new)| old != new)
}

/// A missing newline affects only the sides containing the preceding line.
pub fn side(file: &FileDiff, hunk: &Hunk, side: Side) -> Vec<SideLine> {
    let mut lines: Vec<SideLine> = Vec::new();
    let mut last_belonged = false;
    for line in file.hunk_lines(hunk) {
        let belongs = match line.kind {
            LineKind::Context => true,
            LineKind::Added => side == Side::New,
            LineKind::Removed => side == Side::Old,
            LineKind::NoNewline => {
                if last_belonged && let Some(last) = lines.last_mut() {
                    last.newline = false;
                }
                continue;
            }
        };
        last_belonged = belongs;
        if belongs {
            let text = line.text.get(1..).unwrap_or_default();
            lines.push(SideLine {
                text: String::from_utf8_lossy(text).into_owned(),
                newline: true,
            });
        }
    }
    lines
}

/// Convert to zero-based lines. An empty unified diff range names the preceding line.
pub fn first_line(range: (u32, u32)) -> u32 {
    if range.1 == 0 {
        range.0
    } else {
        range.0.saturating_sub(1)
    }
}

pub fn joined(lines: &[SideLine]) -> String {
    let mut out = String::with_capacity(lines.iter().map(|l| l.text.len() + 1).sum());
    for line in lines {
        out.push_str(&line.text);
        if line.newline {
            out.push('\n');
        }
    }
    out
}

/// Hunks use their original line numbers. Returning `None` leaves a hunk unchanged.
pub fn splice(
    base: &Text,
    file: &FileDiff,
    mut new_side: impl FnMut(usize, &Hunk) -> Option<Vec<SideLine>>,
) -> String {
    let mut out = String::with_capacity(base.len());
    let mut next = 0u32;
    for (i, hunk) in file.hunks.iter().enumerate() {
        let start = first_line(hunk.old).max(next);
        let Some(lines) = new_side(i, hunk) else {
            continue;
        };
        push_lines(&mut out, base, next..start);
        out.push_str(&joined(&lines));
        next = start.saturating_add(hunk.old.1);
    }
    push_lines(&mut out, base, next..base.line_count());
    out
}

fn push_lines(out: &mut String, text: &Text, lines: Range<u32>) {
    if lines.start >= lines.end {
        return;
    }
    let range = line_start(text, lines.start)..line_start(text, lines.end);
    for chunk in text.chunks(range) {
        out.push_str(chunk);
    }
}

pub fn line_start(text: &Text, line: u32) -> Pos {
    if line >= text.line_count() {
        return text.len();
    }
    text.line_range(line).start
}

/// Keep the CR for exact matches unless Git stripped it from the diff.
fn line_at(text: &Text, line: u32) -> (Range<Pos>, bool) {
    let start = line_start(text, line);
    let next = line_start(text, line + 1);
    let newline = next > start && text.rope().byte(next - 1) == b'\n';
    (start..if newline { next - 1 } else { next }, newline)
}

fn matches_at(text: &Text, lines: &[SideLine], at: u32, clean: Clean) -> bool {
    lines.iter().enumerate().all(|(j, expected)| {
        let line = at + j as u32;
        let (raw, newline) = line_at(text, line);
        let range = match clean {
            Clean::AsIs => raw,
            Clean::StripCr => text.line_range(line),
        };
        newline == expected.newline && same_bytes(text, range, expected.text.as_bytes())
    })
}

pub(super) fn same_bytes(text: &Text, range: Range<Pos>, expected: &[u8]) -> bool {
    if range.len() != expected.len() {
        return false;
    }
    let mut rest = expected;
    for chunk in text.chunks(range) {
        let Some((head, tail)) = rest.split_at_checked(chunk.len()) else {
            return false;
        };
        if head != chunk.as_bytes() {
            return false;
        }
        rest = tail;
    }
    rest.is_empty()
}

/// Match only the numbered lines. Equal text elsewhere belongs to a different change.
pub fn locate(text: &Text, lines: &[SideLine], at: u32) -> Option<Range<Pos>> {
    exact(text, lines, at, Clean::AsIs)
}

fn exact(text: &Text, lines: &[SideLine], at: u32, clean: Clean) -> Option<Range<Pos>> {
    let end = at.checked_add(u32::try_from(lines.len()).ok()?)?;
    (end <= text.line_count() && matches_at(text, lines, at, clean))
        .then(|| line_start(text, at)..line_start(text, end))
}

/// Keep adjacent insertions outside. A replacement crossing a boundary loses the hunk.
pub(super) fn mapped(
    log: &ChangeLog,
    version: Version,
    mut at: Range<Pos>,
    final_newline: bool,
) -> Option<Range<Pos>> {
    if at.is_empty() {
        let gap = log.map_gap(version, at.start)?;
        return Some(gap..gap);
    }
    for changes in log.steps_since(version)? {
        if at.is_empty()
            || at.end > changes.len_before()
            || changes.removes(at.start)
            || changes.removes(at.end)
        {
            return None;
        }
        let start = if changes.replaces(at.start) {
            Assoc::Before
        } else {
            Assoc::After
        };
        let end = if changes.replaces(at.end - 1) || (final_newline && at.end == changes.len_before()) {
            Assoc::After
        } else {
            Assoc::Before
        };
        at = changes.map(at.start, start)..changes.map(at.end, end);
    }
    Some(at)
}

/// Returns the failing hunk index on error.
/// Invalid indices take precedence over missing, non-UTF-8 or overlapping hunks.
pub fn swap_sides(text: &Text, file: &FileDiff, hunks: &[usize], from: Side) -> Result<ChangeSet, usize> {
    let to = match from {
        Side::Old => Side::New,
        Side::New => Side::Old,
    };
    let mut wanted = Vec::with_capacity(hunks.len());
    for &i in hunks {
        let hunk = file.hunks.get(i).ok_or(i)?;
        wanted.push((i, from, side(file, hunk, to)));
    }
    replace_sides(text, file, &wanted)
}

/// Errors identify the first missing, non-UTF-8 or overlapping hunk by index.
pub fn replace_sides(
    text: &Text,
    file: &FileDiff,
    wanted: &[(usize, Side, Vec<SideLine>)],
) -> Result<ChangeSet, usize> {
    replacements(text, file, wanted, Clean::AsIs, Eol::Lf, None).map(|(changes, _)| changes)
}

/// Follow disk changes up to the saved text, then the buffer's own edit history.
pub(super) struct Placement<'a> {
    pub saved: &'a Text,
    pub disk: Vec<GutterHunk>,
    pub edits: Option<(Version, &'a ChangeLog)>,
}

impl Placement<'_> {
    fn range(&self, line: u32, side: &[SideLine], clean: Clean) -> Option<Range<Pos>> {
        let after = self.disk.partition_point(|change| change.base_lines.end <= line);
        let end = line.checked_add(u32::try_from(side.len()).ok()?)?;
        if (side.is_empty() && !self.disk.is_empty())
            || self
                .disk
                .get(after)
                .is_some_and(|change| change.base_lines.start < end)
        {
            return None;
        }
        let at = match self.disk[..after].last() {
            Some(change) => change.lines.end + (line - change.base_lines.end),
            None => line,
        };
        let range = exact(self.saved, side, at, clean)?;
        match self.edits {
            Some((version, log)) => mapped(log, version, range, false),
            None => Some(range),
        }
    }
}

/// The replacements in buffer order, with the hunk each inverse belongs to.
pub(super) fn replacements(
    text: &Text,
    file: &FileDiff,
    wanted: &[(usize, Side, Vec<SideLine>)],
    clean: Clean,
    eol: Eol,
    placement: Option<Placement<'_>>,
) -> Result<(ChangeSet, Vec<usize>), usize> {
    let mut edits: Vec<(Range<Pos>, String, usize)> = Vec::with_capacity(wanted.len());
    for (i, from, lines) in wanted {
        let hunk = text_hunk(file, *i).ok_or(*i)?;
        let numbered = match from {
            Side::Old => first_line(hunk.old),
            Side::New => first_line(hunk.new),
        };
        let side = side(file, hunk, *from);
        let (at, found) = if let Some(place) = &placement {
            let range = place.range(numbered, &side, clean).ok_or(*i)?;
            if range.end > text.len() || range.start > range.end {
                return Err(*i);
            }
            let at = text.line_of(range.start);
            if exact(text, &side, at, clean).as_ref() != Some(&range) {
                return Err(*i);
            }
            (at, range)
        } else {
            (numbered, exact(text, &side, numbered, clean).ok_or(*i)?)
        };
        if edits
            .iter()
            .any(|(r, _, _)| r.start < found.end && found.start < r.end)
        {
            return Err(*i);
        }
        let replacement = match clean {
            Clean::AsIs => joined(lines),
            Clean::StripCr => with_breaks(text, at, &side, lines, eol),
        };
        edits.push((found, replacement, *i));
    }
    // An empty place sorts before a range starting at it, so the builder sees ascending edits.
    edits.sort_by_key(|(r, _, _)| (r.start, r.end));
    let mut changes = ChangeSet::builder(text.len());
    let mut order = Vec::with_capacity(edits.len());
    for (range, replacement, i) in edits {
        changes.replace(range, &replacement);
        order.push(i);
    }
    Ok((changes.build(), order))
}

/// Git removed the CRs. Keep each line's own break, including context in a mixed file.
fn with_breaks(text: &Text, at: u32, from: &[SideLine], to: &[SideLine], eol: Eol) -> String {
    let mut breaks: Vec<_> = (0..from.len())
        .map(|i| {
            let line = at + i as u32;
            let (range, newline) = line_at(text, line);
            if !newline {
                eol
            } else if range.end != text.line_range(line).end {
                Eol::CrLf
            } else {
                Eol::Lf
            }
        })
        .collect();
    if from.len() != to.len() || breaks.windows(2).any(|pair| pair[0] != pair[1]) {
        let old = Text::from(joined(from).as_str());
        let new = Text::from(joined(to).as_str());
        for (removed, added) in ned_git::diff_model::line_changes(&old, &new).into_iter().rev() {
            let start = removed.start as usize;
            let mut changed = breaks[start..removed.end as usize].to_vec();
            changed.resize(added.len(), eol);
            breaks.splice(start..removed.end as usize, changed);
        }
    }
    let mut out = String::new();
    for (i, line) in to.iter().enumerate() {
        out.push_str(&line.text);
        if line.newline {
            let ending = breaks.get(i).copied().unwrap_or(eol);
            if ending == Eol::CrLf && !line.text.ends_with('\r') {
                out.push('\r');
            }
            out.push('\n');
        }
    }
    out
}

/// Git stores a symbolic link's target name. A visit reads the target's contents.
pub fn in_buffer(file: &FileDiff) -> bool {
    !file.binary
        && !file.combined
        && file.modes_text().is_none()
        && matches!(file.status, FileStatus::Modified | FileStatus::New)
        && matches!(file.new_mode, Some(0o100644 | 0o100755))
}

/// Whole lines added at either end stay outside the proposal.
/// Overlapping edits or edits that meet inside a line require a new decision.
pub fn rebase(base: &Text, changes: &ChangeSet, since: &ChangeSet) -> Option<ChangeSet> {
    let user = since.edits();
    let mut rebased = ChangeSet::builder(since.len_after());
    let mut next = 0;
    let mut delta: isize = 0;
    let mut end = 0;
    for edit in changes.edits() {
        // Both lists are sorted, so each user edit only needs to shift the offset once.
        while let Some(s) = user.get(next)
            && s.at.end <= edit.at.start
        {
            if s.at.end == edit.at.start && !ends_a_line(base, s) {
                return None;
            }
            delta += isize::try_from(s.text.len()).ok()? - isize::try_from(s.at.len()).ok()?;
            next += 1;
        }
        if let Some(s) = user.get(next) {
            if s.at.start < edit.at.end {
                return None;
            }
            // The replacement must leave the user's following text on a line of its own.
            if s.at.start == edit.at.end && !ends_its_line(base, edit) {
                return None;
            }
        }
        let start = edit.at.start.checked_add_signed(delta)?;
        let stop = edit.at.end.checked_add_signed(delta)?;
        if start < end {
            return None;
        }
        end = stop;
        rebased.replace(start..stop, &edit.text);
    }
    Some(rebased.build())
}

fn ends_a_line(base: &Text, s: &Edit) -> bool {
    if s.text.is_empty() {
        at_line_start(base, s.at.start)
    } else {
        s.text.ends_with('\n')
    }
}

fn ends_its_line(base: &Text, edit: &Edit) -> bool {
    at_line_start(base, edit.at.end) && (edit.text.is_empty() || edit.text.ends_with('\n'))
}

pub(super) fn at_line_start(text: &Text, p: Pos) -> bool {
    p == 0 || (p <= text.len() && text.line_range(text.line_of(p)).start == p)
}

#[cfg(test)]
mod tests {
    use ned_git::parse::diff::parse;

    use super::*;
    use crate::review::decor::Tally;

    fn diff(text: &str) -> DiffSet {
        parse(&text.as_bytes().to_vec().into())
    }

    const TWO_HUNKS: &str = "diff --git f.txt f.txt\nindex 1111111..2222222 100644\n--- f.txt\n+++ f.txt\n\
@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n\
@@ -8,2 +8,3 @@ g\n h\n i\n+j\n";

    fn string(text: &Text) -> String {
        text.slice(0..text.len()).to_cow().into_owned()
    }

    #[test]
    fn decisions_survive_a_fresh_diff_by_content() {
        let d = Keyed::new(diff(TWO_HUNKS));
        let mut decisions = Decisions::default();
        decisions.set(&d, Unit::hunk(0, 1), Decision::Kept);
        let moved = Keyed::new(diff(
            "diff --git f.txt f.txt\n--- f.txt\n+++ f.txt\n@@ -8,2 +10,3 @@ g\n h\n i\n+j\n",
        ));
        assert_eq!(decisions.of(&moved, Unit::hunk(0, 0)), Decision::Kept);
        assert_eq!(decisions.of(&d, Unit::hunk(0, 0)), Decision::Pending);
        let counts = Tally::of(&d, &decisions).all();
        assert_eq!((counts.pending, counts.kept, counts.rejected), (1, 1, 0));
        decisions.retain_in(&Keyed::new(diff("diff --git x x\nnew file mode 100644\n")));
        assert_eq!(decisions, Decisions::default());
    }

    #[test]
    fn neither_side_of_a_buffer_swap_can_use_lossy_text() {
        let patch = b"diff --git f f\n--- f\n+++ f\n@@ -1 +1 @@\n-caf\xe9\n+tea\n";
        let diff = parse(&patch.to_vec().into());
        let file = &diff.files[0];
        assert_eq!(swap_sides(&Text::from("tea\n"), file, &[0], Side::New), Err(0));
        assert_eq!(
            swap_sides(&Text::from("caf\u{fffd}\n"), file, &[0], Side::Old),
            Err(0)
        );
    }

    #[test]
    fn only_git_cleaned_lines_match_crlf_and_context_keeps_its_breaks() {
        let d = diff("diff --git f f\n--- f\n+++ f\n@@ -1,4 +1,3 @@\n a\n-old\n-extra\n+new\n tail\n");
        let file = &d.files[0];
        let mut text = Text::from("a\nnew\r\ntail\n");
        let wanted = [(0, Side::New, side(file, &file.hunks[0], Side::Old))];
        assert_eq!(replace_sides(&text, file, &wanted), Err(0));
        let (change, _) =
            replacements(&text, file, &wanted, Clean::StripCr, Eol::CrLf, None).expect("cleaned");
        change.apply(&mut text);
        assert_eq!(string(&text), "a\nold\r\nextra\r\ntail\n");
    }

    fn beside_b(user: impl FnOnce(&mut ned_text::ChangeSetBuilder)) -> Option<String> {
        let text = Text::from("a\nb\nc\n");
        let mut proposal = ChangeSet::builder(text.len());
        proposal.replace(2..4, "B\n");
        let proposal = proposal.build();
        let mut since = ChangeSet::builder(text.len());
        user(&mut since);
        let since = since.build();
        let rebased = rebase(&text, &proposal, &since)?;
        let mut now = text;
        since.apply(&mut now);
        rebased.apply(&mut now);
        Some(string(&now))
    }

    #[test]
    fn text_typed_at_either_end_of_a_proposal_stays() {
        assert_eq!(
            beside_b(|u| {
                u.insert(2, "pasted\n");
            }),
            Some("a\npasted\nB\nc\n".to_owned())
        );
        assert_eq!(
            beside_b(|u| {
                u.insert(4, "added\n");
            }),
            Some("a\nB\nadded\nc\n".to_owned())
        );
        assert_eq!(
            beside_b(|u| {
                u.replace(0..2, "A\n");
            }),
            Some("A\nB\nc\n".to_owned())
        );
        assert_eq!(
            beside_b(|u| {
                u.delete(4..6);
            }),
            Some("a\nB\n".to_owned())
        );
    }

    #[test]
    fn text_typed_into_a_proposals_lines_refuses_it() {
        assert_eq!(
            beside_b(|u| {
                u.insert(2, "// ");
            }),
            None
        );
        assert_eq!(
            beside_b(|u| {
                u.delete(1..2);
            }),
            None
        );
        assert_eq!(
            beside_b(|u| {
                u.insert(3, "x");
            }),
            None
        );
    }

    #[test]
    fn equal_hunks_are_decided_apart() {
        let d = Keyed::new(diff(
            "diff --git f f\n--- f\n+++ f\n@@ -1,3 +1,3 @@\n a\n-X\n+Y\n b\n@@ -11,3 +11,3 @@\n a\n-X\n+Y\n b\n",
        ));
        let first = Unit::hunk(0, 0);
        let second = Unit::hunk(0, 1);
        assert_ne!(d.key(first), d.key(second));
        let mut decisions = Decisions::default();
        decisions.set(&d, first, Decision::Kept);
        assert_eq!(decisions.of(&d, second), Decision::Pending);
        let counts = Tally::of(&d, &decisions).all();
        assert_eq!((counts.pending, counts.kept), (1, 1));

        let remaining = Keyed::new(diff(
            "diff --git f f\n--- f\n+++ f\n@@ -11,3 +11,3 @@\n a\n-X\n+Y\n b\n",
        ));
        decisions.set(&d, first, Decision::Rejected);
        decisions.retain_in(&remaining);
        assert_eq!(decisions.of(&remaining, first), Decision::Pending);
        decisions.set(&d, second, Decision::Kept);
        assert_eq!(decisions.of(&remaining, first), Decision::Kept);
    }

    #[test]
    fn checkpoint_edits_require_a_regular_file() {
        for (header, editable) in [
            ("index 1111..2222 100755", true),
            ("index 1111..2222 120000", false),
            ("index 1111..2222 160000", false),
            ("index 1111..2222", false),
            ("old mode 100644\nnew mode 100755\nindex 1111..2222", false),
            ("new file mode 100644\nindex 0000..2222", true),
            ("new file mode 120000\nindex 0000..2222", false),
        ] {
            let d = diff(&format!("diff --git f f\n{header}\n"));
            assert_eq!(in_buffer(&d.files[0]), editable, "{header}");
        }
    }

    #[test]
    fn unterminated_unicode_final_line_can_be_located_and_replaced() {
        let d =
            diff("diff --git f f\n--- f\n+++ f\n@@ -1 +1 @@\n-café\n\\ No newline at end of file\n+tea\n");
        let f = &d.files[0];
        let mut text = Text::from("café");
        assert_eq!(locate(&text, &side(f, &f.hunks[0], Side::Old), 0), Some(0..5));
        swap_sides(&text, f, &[0], Side::Old)
            .expect("matches")
            .apply(&mut text);
        assert_eq!(string(&text), "tea\n");
    }
}
