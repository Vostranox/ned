// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Ported from magit's lisp/magit-apply.el (magit 20261005.508, GPL-3.0-or-later;
//! docs/legal/THIRD_PARTY.d/editor-ports.md).
//!
//! Build `git apply` patches as bytes because paths and contents may be non-UTF-8.

use std::ops::Range;
use std::sync::Arc;

use tokio_util::bytes::Bytes;

use crate::blobs::Entry;
use crate::error::PatchError;
use crate::parse::diff::{DiffSet, FileDiff, FileStatus, Hunk};
use crate::parse::quoted_path::RepoPath;

pub fn file_header(path: &str, new_file: bool) -> String {
    header(&quoted(path), new_file)
}

fn header(name: &str, new_file: bool) -> String {
    // git ends a name holding a space with a tab, so that its parser knows where the name stops.
    let tab = if name.contains(' ') { "\t" } else { "" };
    if new_file {
        format!("diff --git {name} {name}\nnew file mode 100644\n--- /dev/null\n+++ {name}{tab}\n")
    } else {
        format!("diff --git {name} {name}\n--- {name}{tab}\n+++ {name}{tab}\n")
    }
}

fn quoted(path: &str) -> String {
    let special = |c: char| c == '"' || c == '\\' || c.is_ascii_control();
    if !path.chars().any(special) {
        return path.to_owned();
    }
    let mut out = String::with_capacity(path.len() + 2);
    out.push('"');
    for c in path.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c.is_ascii_control() => out.push_str(&format!("\\{:03o}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Git checks full IDs in a binary patch and reads `to` from the repository.
/// Only removals specify a mode so intervening mode changes survive.
pub(crate) fn blob_swap(path: &RepoPath, from: &Entry, to: Option<&str>) -> Bytes {
    let name = |side: char| {
        let mut name = format!("\"{side}/");
        for &b in path.as_bytes() {
            if b.is_ascii_alphanumeric() || b"/._-".contains(&b) {
                name.push(char::from(b));
            } else {
                name.push_str(&format!("\\{b:03o}"));
            }
        }
        name + "\""
    };
    let removal = match to {
        Some(_) => String::new(),
        None => format!("deleted file mode {:o}\n", from.mode),
    };
    let none = "0".repeat(from.oid.len());
    Bytes::from(format!(
        "diff --git {} {}\n{removal}index {}..{}\nGIT binary patch\nliteral 0\nHcmV?d00001\n\n",
        name('a'),
        name('b'),
        from.oid,
        to.unwrap_or(&none),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchPath {
    New,
    /// Edit the file under its original name after reversing the rename.
    Original,
    /// Apply the rename along with the selected changes.
    Rename,
}

/// Old and new body indices, zero just after `@@`. `None` marks a filler.
pub type BodyRow = (Option<u32>, Option<u32>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegionLines {
    /// Body lines (0: the line after the `@@` line).
    Body(Range<u32>),
    /// Selected body indices after mapping a line log into a contextual diff.
    Changes(Vec<bool>),
    /// Skip rows with a filler on the selected side, even if the other side changed.
    Rows {
        rows: Arc<[BodyRow]>,
        selected: Range<u32>,
        new: bool,
    },
}

impl RegionLines {
    pub fn patch(
        &self,
        builder: &PatchBuilder<'_>,
        file: usize,
        hunk: usize,
        reverse: bool,
    ) -> Result<Bytes, PatchError> {
        builder.regions(file, [(hunk, self)], reverse)
    }

    fn select<'a>(&self, body: &'a [u8], reverse: bool) -> Result<Region<'a>, PatchError> {
        match self {
            Self::Body(lines) => Region::select(body, |i| lines.contains(&i), reverse),
            Self::Changes(lines) => Region::select(body, |i| lines.get(i as usize) == Some(&true), reverse),
            Self::Rows { rows, selected, new } => {
                let covered = |row: u32| {
                    let (old, added) = rows[row as usize];
                    selected.contains(&row) && if *new { added.is_some() } else { old.is_some() }
                };
                let mut spanned = selected.clone().filter_map(|row| rows.get(row as usize));
                match Region::select_rows(body, rows, covered, reverse) {
                    Err(PatchError::NoChange) if spanned.any(|(old, added)| old != added) => {
                        Err(PatchError::NoChangeOnSide { new: *new })
                    }
                    patch => patch,
                }
            }
        }
    }
}

/// Resolve all file and hunk indices against the snapshot the user saw.
#[derive(Clone, Copy, Debug)]
pub struct PatchBuilder<'a> {
    diff: &'a DiffSet,
    later: Option<&'a DiffSet>,
}

impl<'a> PatchBuilder<'a> {
    pub fn new(diff: &'a DiffSet) -> Self {
        Self { diff, later: None }
    }

    /// Compare the side being replaced to the current file. Refuse overlap because Git
    /// could apply the hunk to another copy of the same lines.
    #[must_use]
    pub fn undoing_below(self, later: &'a DiffSet) -> Self {
        Self {
            later: Some(later),
            ..self
        }
    }

    pub fn files(&self, files: &[usize]) -> Result<Bytes, PatchError> {
        if files.is_empty() {
            return Err(PatchError::NothingSelected);
        }
        let mut patch = Vec::new();
        for &index in files {
            let file = self.file_at(index)?;
            if file.combined {
                return Err(PatchError::Combined);
            }
            extend_lines(&mut patch, file.header_lines());
            patch.extend_from_slice(file.modes_text().unwrap_or_default());
            patch.extend_from_slice(file.rename_text().unwrap_or_default());
            for hunk in &file.hunks {
                let shift = self.shift(
                    file,
                    hunk,
                    hunk.new,
                    ends_changed(body_lines(file.hunk_body(hunk))),
                )?;
                push_moved(&mut patch, file.hunk_text(hunk), shift, shift);
            }
        }
        Ok(Bytes::from(patch))
    }

    /// Reapply a selection built for Reverse. Its new coordinates are in the index.
    /// Match each edit there before letting Git search for context elsewhere in the file.
    pub fn reapply(&self, unstaged: &DiffSet) -> Result<Bytes, PatchError> {
        if self.diff.truncated || unstaged.truncated {
            return Err(PatchError::Truncated);
        }
        let mut patch = Vec::new();
        for file in &self.diff.files {
            if file.status != FileStatus::Modified || file.hunks.is_empty() {
                patch.extend_from_slice(file.raw());
                continue;
            }
            let overlap = || PatchError::Overlap(file.path.clone());
            let (_, work) = unstaged.file(&file.path).ok_or(PatchError::AlreadyApplied)?;
            if work.status != FileStatus::Modified || work.binary || work.combined {
                return Err(overlap());
            }
            let mut changes = work.hunks.iter().flat_map(|h| edits(work, h, b'+')).peekable();
            extend_lines(&mut patch, file.header_lines());
            patch.extend_from_slice(file.modes_text().unwrap_or_default());
            let mut shift = 0;
            for hunk in &file.hunks {
                let mut wanted = edits(file, hunk, b'-').peekable();
                // Earlier reversals in this selection cancel out as Git applies the hunks in order.
                while changes.peek().is_some_and(|(lines, _)| lines.end <= hunk.new.0)
                    && changes.peek() != wanted.peek()
                {
                    let (lines, replacement) = changes.next().ok_or_else(overlap)?;
                    shift += replacement.len() as i64 - lines.len() as i64;
                }
                for edit in wanted {
                    if changes.next() != Some(edit) {
                        return Err(overlap());
                    }
                }
                if changes.peek().is_some_and(|(lines, _)| {
                    lines.start < hunk.new.0 + hunk.new.1 || ends_changed(body_lines(file.hunk_body(hunk)))
                }) {
                    return Err(overlap());
                }
                push_moved(&mut patch, file.hunk_text(hunk), shift, shift);
            }
        }
        Ok(Bytes::from(patch))
    }

    /// Adjust starts for omitted hunks. With `--reverse`, Git searches at the old start
    /// after earlier selected hunks have been undone. A wrong start can match duplicate lines.
    pub fn hunks(&self, file: usize, hunks: &[usize], reverse: bool) -> Result<Bytes, PatchError> {
        let diff = self.hunk_file(file)?;
        let mut order = hunks.to_vec();
        order.sort_unstable();
        order.dedup();
        if order.is_empty() {
            return Err(PatchError::NothingSelected);
        }
        let selected = order
            .iter()
            .map(|&h| diff.hunks.get(h).ok_or(PatchError::NoHunk { file, hunk: h }))
            .collect::<Result<Vec<&Hunk>, PatchError>>()?;
        let size = selected
            .iter()
            .map(|h| diff.hunk_text(h).len() + 8)
            .sum::<usize>();
        let mut patch = with_header_room(diff, size);
        push_header(&mut patch, diff, false);
        // Subtract the net change from selected hunks to isolate the shift from omitted ones.
        let mut added = 0;
        for hunk in selected {
            let offset = i64::from(hunk.new.0) - i64::from(hunk.old.0) - added;
            let shift = if self.later.is_some() {
                let source = if reverse { hunk.new } else { hunk.old };
                self.shift(diff, hunk, source, ends_changed(body_lines(diff.hunk_body(hunk))))?
            } else {
                0
            };
            let (old, new) = if reverse && has_both_sides(hunk) {
                (offset + shift, shift)
            } else {
                (shift, shift - offset)
            };
            push_moved(&mut patch, diff.hunk_text(hunk), old, new);
            added += i64::from(hunk.new.1) - i64::from(hunk.old.1);
        }
        Ok(Bytes::from(patch))
    }

    /// Both lists must be in file order. `rejected` includes hunks already put back
    /// and those selected for undo.
    pub fn parts(
        &self,
        file: usize,
        hunks: &[usize],
        rejected: &[usize],
        path: PatchPath,
        modes: bool,
    ) -> Result<Bytes, PatchError> {
        let diff = self.hunk_file(file)?;
        if hunks.is_empty() && path != PatchPath::Rename && !modes {
            return Err(PatchError::NothingSelected);
        }
        let mut patch = with_header_room(diff, 0);
        match path {
            PatchPath::New if modes => patch.extend_from_slice(&self.modes(file)?),
            PatchPath::New => push_header(&mut patch, diff, false),
            PatchPath::Rename => patch.extend_from_slice(&self.rename(file)?),
            PatchPath::Original => {
                let old = diff.orig.as_ref().ok_or(PatchError::NoPseudoHunk("rename"))?;
                patch.extend_from_slice(header(&old.in_quotes(), false).as_bytes());
            }
        }
        if modes && path != PatchPath::New {
            patch.extend_from_slice(diff.modes_text().ok_or(PatchError::NoPseudoHunk("mode change"))?);
        }
        // Omitted edits still on disk move the old side. Those put back move the new side.
        let (mut old, mut new) = (0, 0);
        let mut wanted = hunks.iter().copied().peekable();
        let mut absent = rejected.iter().copied().peekable();
        for (i, hunk) in diff.hunks.iter().enumerate() {
            let undone = absent.next_if_eq(&i).is_some();
            let delta = i64::from(hunk.new.1) - i64::from(hunk.old.1);
            if wanted.next_if_eq(&i).is_some() {
                push_moved(&mut patch, diff.hunk_text(hunk), old, new);
            } else if undone {
                new -= delta;
            } else {
                old += delta;
            }
        }
        if let Some(hunk) = wanted.next().or_else(|| absent.next()) {
            return Err(PatchError::NoHunk { file, hunk });
        }
        Ok(Bytes::from(patch))
    }

    pub fn hunk(&self, file: usize, hunk: usize, reverse: bool) -> Result<Bytes, PatchError> {
        self.hunks(file, &[hunk], reverse)
    }

    pub fn modes(&self, file: usize) -> Result<Bytes, PatchError> {
        let diff = self.file_at(file)?;
        let modes = diff.modes_text().ok_or(PatchError::NoPseudoHunk("mode change"))?;
        let mut patch = with_header_room(diff, modes.len());
        push_header(&mut patch, diff, false);
        patch.extend_from_slice(modes);
        Ok(Bytes::from(patch))
    }

    pub fn rename(&self, file: usize) -> Result<Bytes, PatchError> {
        let diff = self.file_at(file)?;
        let rename = diff.rename_text().ok_or(PatchError::NoPseudoHunk("rename"))?;
        let mut patch = with_header_room(diff, rename.len());
        extend_lines(&mut patch, diff.header_lines());
        patch.extend_from_slice(rename);
        Ok(Bytes::from(patch))
    }

    /// Line zero follows `@@`. Outside the selection, `-` lines become context (`+` in reverse).
    pub fn region(
        &self,
        file: usize,
        hunk: usize,
        lines: Range<u32>,
        reverse: bool,
    ) -> Result<Bytes, PatchError> {
        RegionLines::Body(lines).patch(self, file, hunk, reverse)
    }

    /// Hunk selections are in display order. Only earlier selected edits shift later starts.
    pub fn regions<'b>(
        &self,
        file: usize,
        hunks: impl IntoIterator<Item = (usize, &'b RegionLines)>,
        reverse: bool,
    ) -> Result<Bytes, PatchError> {
        let diff = self.hunk_file(file)?;
        let mut patch = Vec::new();
        let mut offset = 0;
        let mut empty = PatchError::NoChange;
        for (hunk, lines) in hunks {
            let hunk = diff.hunks.get(hunk).ok_or(PatchError::NoHunk { file, hunk })?;
            match lines.select(diff.hunk_body(hunk), reverse) {
                Ok(body) => offset += self.append_region(&mut patch, diff, hunk, &body, reverse, offset)?,
                Err(PatchError::NoChange) => {}
                Err(err @ PatchError::NoChangeOnSide { .. }) => empty = err,
                Err(err) => return Err(err),
            }
        }
        if patch.is_empty() {
            Err(empty)
        } else {
            Ok(Bytes::from(patch))
        }
    }

    /// `rows` pairs old and new body indices with `None` for fillers. Emit each selected
    /// row's removal before its addition to replace the line in place.
    pub fn rows(
        &self,
        file: usize,
        hunk: usize,
        rows: &[BodyRow],
        selected: impl Fn(u32) -> bool,
        reverse: bool,
    ) -> Result<Bytes, PatchError> {
        let diff = self.hunk_file(file)?;
        let chosen = diff.hunks.get(hunk).ok_or(PatchError::NoHunk { file, hunk })?;
        let body = Region::select_rows(diff.hunk_body(chosen), rows, selected, reverse)?;
        let mut patch = Vec::new();
        self.append_region(&mut patch, diff, chosen, &body, reverse, 0)?;
        Ok(Bytes::from(patch))
    }

    fn append_region(
        &self,
        patch: &mut Vec<u8>,
        diff: &FileDiff,
        hunk: &Hunk,
        body: &Region<'_>,
        reverse: bool,
        offset: i64,
    ) -> Result<i64, PatchError> {
        let counts = body.counts();
        let shift = if reverse {
            self.shift(
                diff,
                hunk,
                hunk.new,
                ends_changed(body.lines.iter().map(|kept| [kept.sign])),
            )?
        } else {
            0
        };
        let start = match (reverse, has_both_sides(hunk)) {
            (true, true) => i64::from(hunk.new.0),
            // Part of a new or deleted file starts at its first line.
            (_, false) if counts.on_both_sides() => 1,
            _ => i64::from(hunk.old.0),
        };
        if patch.is_empty() {
            push_header(patch, diff, counts.on_both_sides());
        }
        let start = start + shift;
        let (old, new) = if reverse {
            (start - offset, start)
        } else {
            (start, start + offset)
        };
        push_region_header(patch, diff.hunk_header(hunk), &counts, old, new);
        body.write(patch);
        Ok(counts.plus as i64 - counts.minus as i64)
    }

    /// Without trailing context Git matches the hunk only at EOF.
    fn shift(
        &self,
        diff: &FileDiff,
        hunk: &Hunk,
        source: (u32, u32),
        ends_changed: bool,
    ) -> Result<i64, PatchError> {
        let Some((_, later)) = self.later.and_then(|set| set.file(&diff.path)) else {
            return Ok(0);
        };
        let lines = source.0..source.0 + source.1;
        let ordinary = later.status == FileStatus::Modified && !later.binary && !later.combined;
        if !ordinary || !has_both_sides(hunk) || lines.is_empty() {
            return Err(PatchError::Overlap(diff.path.clone()));
        }
        let mut shift = 0;
        for (old, new) in later.hunks.iter().flat_map(|h| later.changes(h)) {
            if old.end <= lines.start {
                shift += i64::from(new.end - new.start) - i64::from(old.end - old.start);
            } else if old.start < lines.end || ends_changed {
                return Err(PatchError::Overlap(diff.path.clone()));
            }
        }
        Ok(shift)
    }

    fn file_at(&self, file: usize) -> Result<&'a FileDiff, PatchError> {
        if self.diff.truncated || self.later.is_some_and(|set| set.truncated) {
            return Err(PatchError::Truncated);
        }
        self.diff.files.get(file).ok_or(PatchError::NoFile(file))
    }

    fn hunk_file(&self, file: usize) -> Result<&'a FileDiff, PatchError> {
        let diff = self.file_at(file)?;
        if diff.combined {
            Err(PatchError::Combined)
        } else if diff.binary {
            Err(PatchError::Binary)
        } else {
            Ok(diff)
        }
    }
}

/// Pair each index range with the bytes that must be on disk after Reverse.
fn edits<'a>(
    file: &'a FileDiff,
    hunk: &'a Hunk,
    sign: u8,
) -> impl Iterator<Item = (Range<u32>, Vec<&'a [u8]>)> {
    let mut body = body_lines(file.hunk_body(hunk)).peekable();
    let mut lines = std::iter::from_fn(move || {
        let line = &body.find(|line| line[0] == sign)?[1..];
        Some(if body.peek().is_some_and(|next| next[0] == b'\\') {
            line.strip_suffix(b"\n").unwrap_or(line)
        } else {
            line
        })
    });
    file.changes(hunk).into_iter().map(move |(old, new)| {
        let (index, disk) = if sign == b'+' { (old, new) } else { (new, old) };
        (index, lines.by_ref().take(disk.len()).collect())
    })
}

fn with_header_room(diff: &FileDiff, more: usize) -> Vec<u8> {
    let header = diff.header_lines().map(<[u8]>::len).sum::<usize>();
    Vec::with_capacity(header + diff.path.as_bytes().len() + more)
}

fn extend_lines<'l>(patch: &mut Vec<u8>, lines: impl Iterator<Item = &'l [u8]>) {
    for line in lines {
        patch.extend_from_slice(line);
    }
}

/// Preserve Git's quoting. A mode change alone may have no `---` or `+++` lines.
fn encoded_name(diff: &FileDiff) -> Option<&[u8]> {
    let named = |prefix: &[u8]| {
        diff.header_lines()
            .chain(
                diff.rename_text()
                    .into_iter()
                    .flat_map(|text| text.split_inclusive(|&b| b == b'\n')),
            )
            .find_map(|line| line.strip_prefix(prefix))
            .map(|name| name.strip_suffix(b"\n").unwrap_or(name))
            .map(|name| name.strip_suffix(b"\t").unwrap_or(name))
            .filter(|name| *name != b"/dev/null")
    };
    named(b"+++ ")
        .or_else(|| named(b"rename to "))
        .or_else(|| named(b"copy to "))
        .or_else(|| named(b"--- "))
}

/// Partial changes use the new name on both sides to leave renames and copies alone.
/// A partial addition or deletion can leave the file present on both sides.
fn push_header(patch: &mut Vec<u8>, diff: &FileDiff, on_both_sides: bool) {
    let moved = matches!(diff.status, FileStatus::Renamed | FileStatus::Copied);
    let dropped: &[&[u8]] = match (moved, on_both_sides) {
        (true, _) => &[
            b"similarity index ",
            b"dissimilarity index ",
            b"copy from ",
            b"copy to ",
        ],
        (false, true) => &[b"new file mode ", b"deleted file mode "],
        (false, false) => &[],
    };
    let name = encoded_name(diff);
    let deleted = diff.status == FileStatus::Deleted;
    for (i, line) in diff.header_lines().enumerate() {
        if dropped.iter().any(|prefix| line.starts_with(prefix)) {
            continue;
        }
        let parts: Option<[&[u8]; 4]> = name.and_then(|name| {
            if i == 0 {
                moved.then_some([b"diff --git ", name, b" ", name])
            } else if Some(i) == diff.minus_line() {
                (on_both_sides || !deleted && !line.starts_with(b"--- /dev/null"))
                    .then_some([b"--- ", name, b"", b""])
            } else {
                (on_both_sides && line.starts_with(b"+++ /dev/null")).then_some([b"+++ ", name, b"", b""])
            }
        });
        match parts {
            Some(parts) => {
                patch.extend(parts.into_iter().flatten());
                patch.push(b'\n');
            }
            None => patch.extend_from_slice(line),
        }
    }
}

struct Region<'t> {
    lines: Vec<Kept<'t>>,
}

#[derive(Clone, Copy)]
struct Kept<'t> {
    line: &'t [u8],
    at: usize,
    sign: u8,
    /// The body shows it without its line break, which is a CRLF in the patch.
    crlf: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Counts {
    space: u64,
    plus: u64,
    minus: u64,
}

impl Counts {
    fn on_both_sides(&self) -> bool {
        self.space > 0 || self.plus > 0 && self.minus > 0
    }
}

impl<'t> Region<'t> {
    fn select(body: &'t [u8], selected: impl Fn(u32) -> bool, reverse: bool) -> Result<Self, PatchError> {
        let op = if reverse { b'+' } else { b'-' };
        let mut kept = Vec::new();
        let mut changes = false;
        let mut kept_previous = false;
        for (index, line) in (0_u32..).zip(body_lines(body)) {
            let first = line.first().copied().unwrap_or(b' ');
            let mut keep = |sign| {
                kept.push(Kept {
                    line,
                    at: index as usize,
                    sign,
                    crlf: false,
                });
            };
            if first == b'\\' {
                if kept_previous {
                    keep(first);
                }
                continue;
            }
            kept_previous = true;
            // A bare newline is blank context (`diff.suppressBlankEmpty`), as [`Region::counts`] reads it.
            if matches!(first, b'@' | b' ' | b'\n') || selected(index) {
                changes |= matches!(first, b'+' | b'-');
                keep(first);
            } else if first == op {
                keep(b' ');
            } else {
                kept_previous = false;
            }
        }
        Self::finish(kept, body, changes, reverse)
    }

    /// Keep each `\ No newline` marker with its original line when reordering rows.
    fn select_rows(
        body: &'t [u8],
        rows: &[BodyRow],
        selected: impl Fn(u32) -> bool,
        reverse: bool,
    ) -> Result<Self, PatchError> {
        let lines: Vec<&[u8]> = body_lines(body).collect();
        let mut kept = Vec::new();
        let mut push = |line: Option<u32>, context: bool| {
            let Some(at) = line.map(|l| l as usize) else {
                return;
            };
            let mut keep = |at: usize, line, sign| {
                kept.push(Kept {
                    line,
                    at,
                    sign,
                    crlf: false,
                });
            };
            if let Some(line) = lines.get(at) {
                keep(at, *line, if context { b' ' } else { line[0] });
                if let Some(marker) = lines.get(at + 1).filter(|next| next.first() == Some(&b'\\')) {
                    keep(at + 1, *marker, b'\\');
                }
            }
        };
        let mut changes = false;
        for (row, &(old, new)) in (0_u32..).zip(rows) {
            if old == new {
                push(old, false);
            } else if selected(row) {
                changes = true;
                push(old, false);
                push(new, false);
            } else if reverse {
                push(new, true);
            } else {
                push(old, true);
            }
        }
        Self::finish(kept, body, changes, reverse)
    }

    fn finish(
        mut lines: Vec<Kept<'t>>,
        body: &'t [u8],
        changes: bool,
        reverse: bool,
    ) -> Result<Self, PatchError> {
        if !changes {
            return Err(PatchError::NoChange);
        }
        // A missing newline on context would apply to both sides. If the selection
        // appends more lines, replace the old last line with its terminated form.
        let added = if reverse { b'-' } else { b'+' };
        for i in (1..lines.len().saturating_sub(1)).rev() {
            if lines[i].sign != b'\\'
                || !lines[i + 1..]
                    .iter()
                    .any(|kept| kept.sign == b' ' || kept.sign == added)
            {
                continue;
            }
            let last = lines[i - 1];
            let terminated = Kept {
                sign: added,
                crlf: crlf_once_terminated(body, last.at),
                ..last
            };
            if last.sign == b' ' && last.line[0] != b' ' {
                lines[i - 1].sign = last.line[0];
                lines.insert(i + 1, terminated);
            } else if last.sign == added {
                // An inserted line before retained context is no longer the last line.
                lines[i - 1] = terminated;
                lines.remove(i);
            }
        }
        Ok(Self { lines })
    }

    fn counts(&self) -> Counts {
        let mut counts = Counts::default();
        for kept in &self.lines {
            match kept.sign {
                b' ' | b'\n' => counts.space += 1,
                b'+' => counts.plus += 1,
                b'-' => counts.minus += 1,
                b'\\' | b'#' => {}
                _ => break,
            }
        }
        counts
    }

    fn write(&self, patch: &mut Vec<u8>) {
        for kept in &self.lines {
            patch.push(kept.sign);
            let text = &kept.line[1..];
            match text.strip_suffix(b"\n") {
                Some(text) if kept.crlf && !text.ends_with(b"\r") => {
                    patch.extend_from_slice(text);
                    patch.extend_from_slice(b"\r\n");
                }
                _ => patch.extend_from_slice(text),
            }
        }
    }
}

fn body_lines(body: &[u8]) -> impl Iterator<Item = &[u8]> {
    body.split_inclusive(|&b| b == b'\n')
}

/// The newline in `body` belongs to the diff. Infer the file's line ending from the
/// replacement line or the line before the change.
fn crlf_once_terminated(body: &[u8], at: usize) -> bool {
    let lines: Vec<&[u8]> = body_lines(body).collect();
    let sign = |i: usize| lines.get(i).and_then(|line| line.first()).copied();
    let in_change = |i: &usize| matches!(sign(*i), Some(b'+' | b'-' | b'\\'));
    let start = (0..at).rev().take_while(in_change).last().unwrap_or(at);
    let end = (at..lines.len()).take_while(in_change).last().unwrap_or(at) + 1;
    let own = sign(at);
    let before = (start..at).filter(|&i| sign(i) == own).count();
    let others: Vec<usize> = (start..end)
        .filter(|&i| sign(i) != own && sign(i) != Some(b'\\'))
        .collect();
    let terminated = |i: &usize| sign(i + 1) != Some(b'\\');
    others
        .get(before)
        .or(others.last())
        .copied()
        .filter(terminated)
        .or_else(|| start.checked_sub(1))
        .is_some_and(|i| lines[i].ends_with(b"\r\n"))
}

/// Display diffs can contain partial hunks, renames and mode changes that line edits cannot apply.
pub fn is_text_patch(file: &FileDiff) -> bool {
    if file.binary || file.combined || file.rename_text().is_some() || file.modes_text().is_some() {
        return false;
    }
    let mut header = file.header_lines().skip(1).skip_while(|line| {
        line.starts_with(b"index ")
            || line.starts_with(b"new file mode ")
            || line.starts_with(b"deleted file mode ")
    });
    let mut named = |prefix: &[u8]| {
        header
            .next()
            .and_then(|line| line.strip_prefix(prefix))
            .is_some_and(|name| !name.trim_ascii().is_empty())
    };
    named(b"--- ")
        && named(b"+++ ")
        && header.next().is_none()
        && file.hunks.iter().all(|h| valid_ranges(file.hunk_header(h)))
        && file.complete_hunks()
}

/// A missing or unreadable count must never be taken for an explicit zero.
fn valid_ranges(header: &[u8]) -> bool {
    let Some(g) = groups(header) else {
        return false;
    };
    let parse = |range: Range<usize>| std::str::from_utf8(&header[range]).ok()?.parse::<u32>().ok();
    let valid = |start, count: Option<Range<usize>>| {
        parse(start)
            .zip(count.map_or(Some(1), parse))
            .is_some_and(|(first, lines)| first > 0 || lines == 0)
    };
    valid(g.old_start, g.old_count) && valid(g.new_start, g.new_count)
}

/// The positions of the four numbers of `@@ -a[,b] +c[,d] @@`.
#[derive(Debug)]
struct Groups {
    old_start: Range<usize>,
    old_count: Option<Range<usize>>,
    new_start: Range<usize>,
    new_count: Option<Range<usize>>,
}

fn digits(line: &[u8], from: usize) -> Option<Range<usize>> {
    let len = line
        .get(from..)?
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    (len > 0).then_some(from..from + len)
}

fn groups(line: &[u8]) -> Option<Groups> {
    if !line.starts_with(b"@@ -") {
        return None;
    }
    let old_start = digits(line, 4)?;
    let mut at = old_start.end;
    let old_count = if line.get(at) == Some(&b',') {
        let count = digits(line, at + 1)?;
        at = count.end;
        Some(count)
    } else {
        None
    };
    if line.get(at..at + 2) != Some(&b" +"[..]) {
        return None;
    }
    let new_start = digits(line, at + 2)?;
    at = new_start.end;
    let new_count = if line.get(at) == Some(&b',') {
        let count = digits(line, at + 1)?;
        at = count.end;
        Some(count)
    } else {
        None
    };
    (line.get(at..at + 3) == Some(&b" @@"[..])).then_some(Groups {
        old_start,
        old_count,
        new_start,
        new_count,
    })
}

fn number(line: &[u8], range: &Range<usize>) -> i64 {
    std::str::from_utf8(&line[range.clone()])
        .ok()
        .and_then(|d| d.parse().ok())
        .unwrap_or(0)
}

/// Git anchors new and deleted files at their ends.
fn has_both_sides(hunk: &Hunk) -> bool {
    hunk.old.0 != 0 && hunk.new.0 != 0
}

fn ends_changed<L: AsRef<[u8]>>(lines: impl Iterator<Item = L>) -> bool {
    lines
        .filter_map(|line| line.as_ref().first().copied())
        .filter(|&sign| sign != b'\\')
        .last()
        .is_some_and(|sign| matches!(sign, b'+' | b'-'))
}

fn push_moved(patch: &mut Vec<u8>, hunk: &[u8], old: i64, new: i64) {
    let Some(groups) = groups(hunk).filter(|_| (old, new) != (0, 0)) else {
        patch.extend_from_slice(hunk);
        return;
    };
    let moved = |range: &Range<usize>, by: i64| (number(hunk, range) + by).to_string();
    patch.extend_from_slice(&hunk[..groups.old_start.start]);
    patch.extend_from_slice(moved(&groups.old_start, old).as_bytes());
    patch.extend_from_slice(&hunk[groups.old_start.end..groups.new_start.start]);
    patch.extend_from_slice(moved(&groups.new_start, new).as_bytes());
    patch.extend_from_slice(&hunk[groups.new_start.end..]);
}

fn push_region_header(patch: &mut Vec<u8>, header: &[u8], counts: &Counts, old: i64, new: i64) {
    let Some(groups) = groups(header) else {
        patch.extend_from_slice(header);
        return;
    };
    let after_old = groups.old_count.as_ref().map_or(groups.old_start.end, |c| c.end);
    let after_new = groups.new_count.as_ref().map_or(groups.new_start.end, |c| c.end);
    let range = |start: i64, changed: u64| format!("{start},{}", counts.space + changed);
    patch.extend_from_slice(&header[..groups.old_start.start]);
    patch.extend_from_slice(range(old, counts.minus).as_bytes());
    patch.extend_from_slice(&header[after_old..groups.new_start.start]);
    patch.extend_from_slice(range(new, counts.plus).as_bytes());
    patch.extend_from_slice(&header[after_new..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::diff;

    #[test]
    fn a_blob_swap_names_both_blobs_and_no_contents() {
        let from = Entry {
            oid: "ab12".into(),
            mode: 0o100_755,
        };
        let swap = |path: &[u8], to| {
            let patch = blob_swap(&RepoPath::from_bytes(path), &from, to);
            String::from_utf8(patch.to_vec()).expect("escaped")
        };
        assert_eq!(
            swap(b"d/a \"\xe9.txt", Some("cd34")),
            "diff --git \"a/d/a\\040\\042\\351.txt\" \"b/d/a\\040\\042\\351.txt\"\nindex ab12..cd34\n\
             GIT binary patch\nliteral 0\nHcmV?d00001\n\n"
        );
        assert_eq!(
            swap(b"a.txt", None),
            "diff --git \"a/a.txt\" \"b/a.txt\"\ndeleted file mode 100755\nindex ab12..0000\n\
             GIT binary patch\nliteral 0\nHcmV?d00001\n\n"
        );
    }

    const THREE_HUNKS: &str = "\
diff --git a.txt a.txt
index bab081f..f61dc19 100644
--- a.txt
+++ a.txt
@@ -2,6 +2,7 @@
 line 2
 line 3
 line 4
+inserted
 line 5
 line 6
 line 7
@@ -10,6 +11,7 @@
 line 10
 line 11
 line 12
+inserted
 line 13
 line 14
 line 15
@@ -18,6 +20,7 @@
 line 18
 line 19
 line 20
+inserted
 line 21
 line 22
 line 23
";

    fn parsed(text: &'static str) -> DiffSet {
        diff::parse(&Bytes::from_static(text.as_bytes()))
    }

    fn text(bytes: &Bytes) -> &str {
        std::str::from_utf8(bytes).unwrap()
    }

    #[test]
    fn a_text_patch_needs_both_headers_and_all_the_lines_of_every_hunk() {
        let valid = |section: &str| {
            let raw = Bytes::from(format!("diff --git f f\n{section}"));
            is_text_patch(&diff::parse_file(raw))
        };
        assert!(is_text_patch(&parsed(THREE_HUNKS).files[0]));
        assert!(valid("--- f\n+++ f\n@@ -1 +0,0 @@\n-old\n"));
        assert!(valid(
            "new file mode 100644\n--- /dev/null\n+++ f\n@@ -0,0 +1 @@\n+new\n"
        ));
        assert!(valid(
            "--- f\n+++ f\n@@ -1 +1 @@ heading\n-old\n+new\n\\ No newline at end of file\n"
        ));
        for section in [
            "Binary files f and f differ\n",
            "--- f\n+++ f\n",
            "--- f\n@@ -1 +1 @@\n-old\n+new\n",
            "old mode 100644\nnew mode 100755\n--- f\n+++ f\n@@ -1 +1 @@\n-old\n+new\n",
            "rename from f\nrename to g\n--- f\n+++ g\n@@ -1 +1 @@\n-old\n+new\n",
            "--- f\n+++ f\n@@@ -1 -1 +1 @@@\n-old\n+new\n",
            "--- f\n+++ f\n@@ -1,2 +1 @@\n-old\n+new\n",
            "--- f\n+++ f\n@@ -1 +1 @@\n-old\n+new",
            "--- f\n+++ f\n@@ -1 +1 @@\n-old\n+new\n+extra\n",
            "--- f\n+++ f\n@@ -1 +1 @@\n-old\n+new\n@@ -3 +3 @@\n-last\n",
            "--- f\n+++ f\n@@ -1 @@\n-old\n",
            "--- f\n+++ f\n@@ -1 +0,4294967296 @@\n-old\n",
            "--- f\n+++ f\n@@ -1 +1 @@\n-old\n+new\ntrailing text\n",
        ] {
            assert!(!valid(section), "{section:?}");
        }
    }

    #[test]
    fn a_region_patch_keeps_a_bare_blank_context_line_outside_the_region() {
        let diff = parsed(
            "diff --git a/m.txt b/m.txt\nindex 1111111..2222222 100644\n--- a/m.txt\n+++ b/m.txt\n\
             @@ -1,5 +1,5 @@\n a\n-x\n+X\n\n-b\n+B\n c\n",
        );
        let patch = PatchBuilder::new(&diff).region(0, 0, 4..6, false).unwrap();
        assert!(
            text(&patch).ends_with("@@ -1,5 +1,5 @@\n a\n x\n\n-b\n+B\n c\n"),
            "staging the second change keeps the blank line: {}",
            text(&patch)
        );
        let reverse = PatchBuilder::new(&diff).region(0, 0, 5..6, true).unwrap();
        assert!(
            text(&reverse).ends_with("@@ -1,4 +1,5 @@\n a\n X\n\n+B\n c\n"),
            "discarding the added line keeps it too: {}",
            text(&reverse)
        );
    }

    #[test]
    fn a_row_patch_replaces_the_rows_lines_where_they_stand() {
        let diff = parsed(
            "diff --git a/m.txt b/m.txt\nindex 1111111..2222222 100644\n--- a/m.txt\n+++ b/m.txt\n\
             @@ -1,4 +1,4 @@\n a\n-b\n-c\n+B\n+C\n d\n",
        );
        let rows = [
            (Some(0), Some(0)),
            (Some(1), Some(3)),
            (Some(2), Some(4)),
            (Some(5), Some(5)),
        ];
        let patch = PatchBuilder::new(&diff)
            .rows(0, 0, &rows, |row| row == 1, false)
            .unwrap();
        assert!(
            text(&patch).ends_with("@@ -1,4 +1,4 @@\n a\n-b\n+B\n c\n d\n"),
            "staging the second row replaces b with B and keeps c: {}",
            text(&patch)
        );
        let reverse = PatchBuilder::new(&diff)
            .rows(0, 0, &rows, |row| row == 2, true)
            .unwrap();
        assert!(
            text(&reverse).ends_with("@@ -1,4 +1,4 @@\n a\n B\n-c\n+C\n d\n"),
            "unstaging the third row keeps B: {}",
            text(&reverse)
        );
        assert_eq!(
            PatchBuilder::new(&diff).rows(0, 0, &rows, |row| row == 0, false),
            Err(PatchError::NoChange)
        );
    }

    #[test]
    fn a_context_only_region_does_not_shift_the_next_selected_change() {
        let diff = parsed(THREE_HUNKS);
        let builder = PatchBuilder::new(&diff);
        let change = RegionLines::Body(3..4);
        let context = RegionLines::Body(0..3);
        let parts = [(0, &change), (1, &context), (2, &change)];
        for reverse in [false, true] {
            assert_eq!(
                builder.regions(0, parts, reverse),
                builder.hunks(0, &[0, 2], reverse)
            );
        }
    }

    #[test]
    fn a_reversed_patch_starts_where_its_hunk_stands_in_the_file_it_goes_to() {
        let diff = parsed(THREE_HUNKS);
        let builder = PatchBuilder::new(&diff);
        let headers = |patch: Bytes| -> Vec<String> {
            text(&patch)
                .lines()
                .filter(|l| l.starts_with("@@"))
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(
            headers(builder.hunks(0, &[1, 2], true).unwrap()),
            ["@@ -11,6 +11,7 @@", "@@ -19,6 +20,7 @@"],
            "each old start moved by the offset of the hunk left out before them"
        );
        assert_eq!(headers(builder.hunk(0, 2, true).unwrap()), ["@@ -20,6 +20,7 @@"]);
        assert_eq!(
            headers(builder.hunks(0, &[0, 2], true).unwrap()),
            ["@@ -2,6 +2,7 @@", "@@ -19,6 +20,7 @@"],
            "the hunk left out between them stays in the file"
        );
        let later = parsed(
            "diff --git m.txt m.txt\nindex 1111111..2222222 100644\n--- m.txt\n+++ m.txt\n\
             @@ -30,3 +40,3 @@\n a\n-b\n+B\n c\n",
        );
        let region = PatchBuilder::new(&later).region(0, 0, 1..3, true).unwrap();
        assert!(
            text(&region).ends_with("@@ -40,3 +40,3 @@\n a\n-b\n+B\n c\n"),
            "{}",
            text(&region)
        );
        let rows = [(Some(0), Some(0)), (Some(1), Some(2)), (Some(3), Some(3))];
        let row = PatchBuilder::new(&later)
            .rows(0, 0, &rows, |r| r == 1, true)
            .unwrap();
        assert!(
            text(&row).ends_with("@@ -40,3 +40,3 @@\n a\n-b\n+B\n c\n"),
            "{}",
            text(&row)
        );
        let added = parsed(
            "diff --git new.txt new.txt\nnew file mode 100644\nindex 0000000..1111111\n\
             --- /dev/null\n+++ new.txt\n@@ -0,0 +1,2 @@\n+a\n+b\n",
        );
        assert_eq!(
            PatchBuilder::new(&added).hunk(0, 0, true),
            PatchBuilder::new(&added).hunk(0, 0, false),
            "a new file's hunk keeps magit's starts"
        );
    }

    #[test]
    fn a_patch_undoing_lines_below_later_changes_follows_them() {
        let diff = parsed(THREE_HUNKS);
        // On top of it: two lines more before line 2, one line less at 10, line 26 changed.
        let later = parsed(
            "diff --git a.txt a.txt\nindex f61dc19..1111111 100644\n--- a.txt\n+++ a.txt\n\
             @@ -1,2 +1,4 @@\n line 1\n+a\n+b\n line 2\n@@ -9,3 +11,2 @@\n x\n-y\n z\n@@ -25,3 +26,3 @@\n x\n-y\n+Y\n z\n",
        );
        let builder = PatchBuilder::new(&diff).undoing_below(&later);
        let headers = |patch: Bytes| -> Vec<String> {
            text(&patch)
                .lines()
                .filter(|l| l.starts_with("@@"))
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(
            headers(builder.hunks(0, &[0, 1], true).unwrap()),
            ["@@ -4,6 +4,7 @@", "@@ -11,6 +12,7 @@"]
        );
        assert_eq!(
            headers(builder.region(0, 1, 3..4, true).unwrap()),
            ["@@ -12,6 +12,7 @@"]
        );
        let overlap = Err(PatchError::Overlap(crate::parse::quoted_path::RepoPath::from(
            "a.txt",
        )));
        assert_eq!(builder.hunk(0, 2, true), overlap);
        assert_eq!(builder.files(&[0]), overlap);
        let end = parsed(
            "diff --git a.txt a.txt\nindex 1..2 100644\n--- a.txt\n+++ a.txt\n@@ -1,3 +1,4 @@\n a\n b\n c\n+d\n",
        );
        let more = parsed(
            "diff --git a.txt a.txt\nindex 2..3 100644\n--- a.txt\n+++ a.txt\n@@ -2,3 +2,4 @@\n b\n c\n d\n+e\n",
        );
        assert_eq!(
            PatchBuilder::new(&end).undoing_below(&more).hunk(0, 0, true),
            overlap
        );
    }

    #[test]
    fn a_cut_diff_on_either_side_cannot_supply_a_patch() {
        let diff = parsed(THREE_HUNKS);
        let mut cut = diff.clone();
        cut.truncated = true;
        assert_eq!(PatchBuilder::new(&cut).files(&[0]), Err(PatchError::Truncated));
        assert_eq!(
            PatchBuilder::new(&diff).undoing_below(&cut).hunk(0, 0, true),
            Err(PatchError::Truncated)
        );
    }

    #[test]
    fn reversing_a_hunk_at_zero_checks_both_empty_sides_for_overlap() {
        let diff = |hunk: &str| {
            diff::parse(&Bytes::from(format!(
                "diff --git a a\nindex 1111..2222 100644\n--- a\n+++ a\n{hunk}"
            )))
        };
        for (staged, later) in [
            ("@@ -0,0 +1 @@\n+mine\n", "@@ -1 +1 @@\n-mine\n+theirs\n"),
            ("@@ -1 +0,0 @@\n-mine\n", "@@ -0,0 +1 @@\n+theirs\n"),
        ] {
            let (staged, later) = (diff(staged), diff(later));
            let builder = PatchBuilder::new(&staged).undoing_below(&later);
            for result in [
                builder.hunk(0, 0, true),
                builder.region(0, 0, 0..1, true),
                builder.files(&[0]),
            ] {
                assert!(matches!(result, Err(PatchError::Overlap(_))));
            }
        }
    }

    #[test]
    fn pseudo_hunks_and_refusals() {
        let renamed = parsed(
            "diff --git old.txt new.txt\nsimilarity index 80%\nrename from old.txt\nrename to new.txt\n\
             index 1..2 100644\n--- old.txt\n+++ new.txt\n@@ -1,2 +1,2 @@\n a\n-b\n+c\n",
        );
        let builder = PatchBuilder::new(&renamed);
        let hunk = builder.hunk(0, 0, false).unwrap();
        assert!(
            text(&hunk).contains("--- new.txt\n+++ new.txt\n"),
            "{}",
            text(&hunk)
        );
        let rename = builder.rename(0).unwrap();
        assert!(
            text(&rename).ends_with("--- old.txt\n+++ new.txt\nrename from old.txt\nrename to new.txt\n")
        );
        assert_eq!(builder.modes(0), Err(PatchError::NoPseudoHunk("mode change")));
        let whole = builder.files(&[0]).unwrap();
        assert!(text(&whole).contains("rename from old.txt"));
        assert_eq!(builder.hunks(0, &[], false), Err(PatchError::NothingSelected));
        assert_eq!(
            builder.hunk(0, 5, false),
            Err(PatchError::NoHunk { file: 0, hunk: 5 })
        );
        assert_eq!(builder.files(&[3]), Err(PatchError::NoFile(3)));
        let combined = parsed("diff --cc c.txt\nindex 1,2..3\n@@@ -1,1 -1,1 +1,1 @@@\n- a\n +b\n");
        assert_eq!(
            PatchBuilder::new(&combined).hunk(0, 0, false),
            Err(PatchError::Combined)
        );
    }
}
