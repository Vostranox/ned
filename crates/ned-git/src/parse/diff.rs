// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Unified diffs from `git diff --no-prefix`. Ranges refer to the original bytes.
//! Mode changes and renames become separate pseudo-hunks.

use std::collections::HashSet;
use std::ops::Range;

use memchr::memchr;
use ned_base::Merge;
use tokio_util::bytes::{Bytes, BytesMut};

use super::quoted_path::{self, RepoPath};
use super::status_v2::{Change, Code, Status};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffSet {
    pub files: Vec<FileDiff>,
    /// Output reached its collection limit, or a streamed file was too large and omitted.
    pub truncated: bool,
}

impl DiffSet {
    pub(crate) fn protect(&mut self, paths: &HashSet<RepoPath>) {
        if !paths.is_empty() {
            for file in &mut self.files {
                file.protected = paths.contains(&file.path);
            }
        }
    }

    pub fn file(&self, path: &RepoPath) -> Option<(usize, &FileDiff)> {
        self.files.iter().enumerate().find(|(_, f)| &f.path == path)
    }

    /// Fill the remainder of a worktree or index diff from the corresponding column of status.
    pub fn add_status(&mut self, status: &Status, cached: bool) {
        let seen: HashSet<_> = self.files.iter().map(|f| f.path.clone()).collect();
        self.files.extend(status.entries.iter().filter_map(|entry| {
            if seen.contains(&entry.path) {
                return None;
            }
            let (code, rename) = match &entry.change {
                Change::Tracked {
                    index,
                    worktree,
                    rename,
                    ..
                } => (if cached { *index } else { *worktree }, rename.as_ref()),
                Change::Unmerged { .. } if !cached => (Code::Unmerged, None),
                _ => return None,
            };
            let mut file = FileDiff::deferred(entry.path.clone(), code)?;
            if matches!(code, Code::Renamed | Code::Copied)
                && let Some(rename) = rename
            {
                file.orig = Some(rename.from.clone());
                file.similarity = Some(rename.score);
            }
            Some(file)
        }));
    }

    /// After a file changes, a hunk needs a unique body and the same position on each unchanged side.
    pub fn same_hunks(&self, shown: &FileDiff, hunks: &[usize]) -> Option<(usize, Vec<usize>)> {
        let (index, now) = self.file(&shown.path)?;
        if self.truncated || now.status != shown.status || now.orig != shown.orig {
            return None;
        }
        if now == shown {
            return hunks
                .iter()
                .all(|&at| at < now.hunks.len())
                .then(|| (index, hunks.to_vec()));
        }
        let ((old, new), (left, right)) = (shown.blobs()?, now.blobs()?);
        let same = |a: &str, b: &str| a == b && a.bytes().any(|b| b != b'0');
        let (before, after) = (same(old, left), same(new, right));
        if !before && !after {
            return None;
        }
        let unique = |file: &FileDiff, body: &[u8]| {
            let mut copies = file
                .hunks
                .iter()
                .enumerate()
                .filter(|(_, h)| file.hunk_body(h) == body);
            let (at, _) = copies.next()?;
            copies.next().is_none().then_some(at)
        };
        let found = hunks.iter().map(|&at| {
            let was = shown.hunks.get(at)?;
            let body = shown.hunk_body(was);
            unique(shown, body)?;
            let at = unique(now, body)?;
            let is = &now.hunks[at];
            ((!before || was.old == is.old) && (!after || was.new == is.new)).then_some(at)
        });
        Some((index, found.collect::<Option<_>>()?))
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileStatus {
    Modified,
    New,
    Deleted,
    Renamed,
    Copied,
    Unmerged,
}

impl FileStatus {
    pub fn label(self) -> &'static str {
        match self {
            FileStatus::Modified => "modified",
            FileStatus::New | FileStatus::Copied => "new file",
            FileStatus::Deleted => "deleted",
            FileStatus::Renamed => "renamed",
            FileStatus::Unmerged => "unmerged",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    raw: Bytes,
    header: Vec<Range<usize>>,
    minus_line: Option<usize>,
    modes: Option<Range<usize>>,
    rename: Option<Range<usize>>,
    pub hunks: Vec<Hunk>,
    pub path: RepoPath,
    /// The old name of a renamed or copied file, or of a file whose `---` line names another path.
    pub orig: Option<RepoPath>,
    pub status: FileStatus,
    pub old_mode: Option<u32>,
    pub new_mode: Option<u32>,
    /// Rename or copy similarity, in percent.
    pub similarity: Option<u8>,
    pub binary: bool,
    /// A checkpoint cannot establish whether this addition is safe to remove.
    pub protected: bool,
    /// A combined diff or unmerged path cannot be applied hunk by hunk.
    pub combined: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    span: Range<usize>,
    header_len: usize,
    heading: Range<usize>,
    /// The old range: first line and line count.
    pub old: (u32, u32),
    /// The new range: first line and line count.
    pub new: (u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LineKind {
    Context,
    Added,
    Removed,
    NoNewline,
}

impl LineKind {
    /// Combined diffs have one column per parent, so ` +` counts as added.
    pub fn of_prefix(prefix: &[u8]) -> LineKind {
        if prefix.first() == Some(&b'\\') {
            return LineKind::NoNewline;
        }
        match prefix.iter().find(|&&b| b != b' ') {
            Some(b'+') => LineKind::Added,
            Some(b'-') => LineKind::Removed,
            _ => LineKind::Context,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConflictPart {
    Marker,
    Ours,
    Base,
    Theirs,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ConflictScan(Option<ConflictPart>, usize);

impl ConflictScan {
    /// Only scan the result for conflict markers. Removed lines belong to a parent.
    pub fn line(&mut self, kind: LineKind, code: &[u8]) -> Option<ConflictPart> {
        if matches!(kind, LineKind::Removed | LineKind::NoNewline) {
            return None;
        }
        if self.0.is_none() {
            self.1 = code.iter().take_while(|&&b| b == b'<').count();
        }
        let width = self.1;
        let marker = |c: u8| {
            width > 0
                && code.get(..width).is_some_and(|run| run.iter().all(|&b| b == c))
                && code.get(width).is_none_or(u8::is_ascii_whitespace)
        };
        let next = match self.0 {
            None if kind == LineKind::Added && marker(b'<') => Some(ConflictPart::Ours),
            Some(ConflictPart::Ours) if marker(b'|') => Some(ConflictPart::Base),
            Some(ConflictPart::Ours | ConflictPart::Base)
                if marker(b'=') && code.strip_suffix(b"\r").unwrap_or(code).len() == width =>
            {
                Some(ConflictPart::Theirs)
            }
            Some(ConflictPart::Theirs) if marker(b'>') => None,
            part => return part,
        };
        self.0 = next;
        Some(ConflictPart::Marker)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HunkLine<'a> {
    pub kind: LineKind,
    /// The line with its prefix and without its newline.
    pub text: &'a [u8],
    /// The line without its prefix.
    pub code: &'a [u8],
    pub conflict: Option<ConflictPart>,
}

impl FileDiff {
    fn empty(path: RepoPath) -> Self {
        Self {
            raw: Bytes::new(),
            header: Vec::new(),
            minus_line: None,
            modes: None,
            rename: None,
            hunks: Vec::new(),
            path,
            orig: None,
            status: FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            similarity: None,
            binary: false,
            protected: false,
            combined: false,
        }
    }

    pub fn deferred(path: RepoPath, code: Code) -> Option<Self> {
        let mut file = Self::empty(path);
        file.status = match code {
            Code::Unmodified => return None,
            Code::Modified | Code::TypeChanged => FileStatus::Modified,
            Code::Added => FileStatus::New,
            Code::Deleted => FileStatus::Deleted,
            Code::Renamed => FileStatus::Renamed,
            Code::Copied => FileStatus::Copied,
            Code::Unmerged => FileStatus::Unmerged,
        };
        file.combined = code == Code::Unmerged;
        Some(file)
    }

    /// Whether opening this file needs a path-limited diff.
    pub fn is_deferred(&self) -> bool {
        self.raw.is_empty()
    }

    /// Git reported an unmerged path without any patch for it.
    pub fn is_unmerged_marker(&self) -> bool {
        self.raw.starts_with(UNMERGED_PATH)
    }

    pub fn raw(&self) -> &Bytes {
        &self.raw
    }

    /// The file header lines with their newlines, excluding mode-change and rename pseudo-hunks.
    pub fn header_lines(&self) -> impl Iterator<Item = &[u8]> {
        self.header.iter().map(|r| &self.raw[r.clone()])
    }

    pub fn minus_line(&self) -> Option<usize> {
        self.minus_line
    }

    pub fn modes_text(&self) -> Option<&[u8]> {
        self.modes.clone().map(|r| &self.raw[r])
    }

    pub fn rename_text(&self) -> Option<&[u8]> {
        self.rename.clone().map(|r| &self.raw[r])
    }

    /// The `index` line's blob IDs may be abbreviated or all zeros for a missing side.
    pub fn blobs(&self) -> Option<(&str, &str)> {
        let ids = self
            .header_lines()
            .find_map(|line| line.strip_prefix(b"index "))?;
        let ids = ids.split(|&b| matches!(b, b' ' | b'\n')).next()?;
        std::str::from_utf8(ids).ok()?.split_once("..")
    }

    /// Old and new line ranges, 1-based and end exclusive, without context.
    /// An empty range marks an insertion point before its start line.
    pub fn changes(&self, hunk: &Hunk) -> Vec<(Range<u32>, Range<u32>)> {
        let mut changes: Vec<(Range<u32>, Range<u32>)> = Vec::new();
        // An empty side names the line before it.
        let first = |(start, count): (u32, u32)| if count == 0 { start + 1 } else { start };
        let (mut old, mut new) = (first(hunk.old), first(hunk.new));
        let mut in_change = false;
        for line in self.hunk_lines(hunk) {
            match line.kind {
                LineKind::NoNewline => continue,
                LineKind::Context => {
                    old += 1;
                    new += 1;
                    in_change = false;
                    continue;
                }
                LineKind::Removed | LineKind::Added if !in_change => {
                    changes.push((old..old, new..new));
                    in_change = true;
                }
                LineKind::Removed | LineKind::Added => {}
            }
            if let Some((replaced, with)) = changes.last_mut() {
                if line.kind == LineKind::Removed {
                    old += 1;
                    replaced.end = old;
                } else {
                    new += 1;
                    with.end = new;
                }
            }
        }
        changes
    }

    pub fn hunk_body(&self, hunk: &Hunk) -> &[u8] {
        &self.raw[hunk.span.start + hunk.header_len..hunk.span.end]
    }

    pub fn hunk_text(&self, hunk: &Hunk) -> &[u8] {
        &self.raw[hunk.span.clone()]
    }

    pub fn hunk_header(&self, hunk: &Hunk) -> &[u8] {
        &self.raw[hunk.span.start..hunk.span.start + hunk.header_len]
    }

    /// The function context after the hunk's closing `@@`.
    pub fn hunk_heading(&self, hunk: &Hunk) -> &[u8] {
        &self.raw[hunk.heading.clone()]
    }

    pub fn hunk_lines(&self, hunk: &Hunk) -> impl Iterator<Item = HunkLine<'_>> {
        let body = self.hunk_body(hunk);
        let columns = self.prefix_columns(hunk);
        let mut conflicts = self.combined.then(ConflictScan::default);
        Lines::new(body).map(move |(_, line)| {
            let text = line.strip_suffix(b"\n").unwrap_or(line);
            let (prefix, code) = text.split_at(columns.min(text.len()));
            let kind = LineKind::of_prefix(prefix);
            HunkLine {
                kind,
                text,
                code,
                conflict: conflicts.as_mut().and_then(|scan| scan.line(kind, code)),
            }
        })
    }

    /// Combined hunk headers have one more `@` than there are parent columns.
    pub fn prefix_columns(&self, hunk: &Hunk) -> usize {
        if !self.combined {
            return 1;
        }
        let ats = self.hunk_header(hunk).iter().take_while(|&&b| b == b'@').count();
        ats.saturating_sub(1).max(1)
    }
}

impl Hunk {
    pub fn line_count(&self, file: &FileDiff) -> usize {
        file.hunk_lines(self).count()
    }
}

// A stream delivers whole files. A final empty batch can carry just the truncation marker.
impl Merge for DiffSet {
    fn merge(&mut self, later: Self) {
        self.files.extend(later.files);
        self.truncated |= later.truncated;
    }

    fn weight(&self) -> usize {
        self.files.iter().map(|f| f.raw.len()).sum::<usize>() + usize::from(self.truncated)
    }
}

pub fn parse(out: &Bytes) -> DiffSet {
    captured(out, false)
}

/// At the capture limit only sections followed by another file header are safe to use.
pub fn captured(out: &Bytes, truncated: bool) -> DiffSet {
    let files = sections(out)
        .take_while(|range| !truncated || range.end < out.len())
        .map(|range| parse_file(out.slice(range)))
        .collect();
    DiffSet { files, truncated }
}

const UNMERGED_PATH: &[u8] = b"* Unmerged path ";

/// Git reports conflicts on both sides of the index. Only the worktree owns the row.
pub(crate) fn index_diff(out: &Bytes, truncated: bool, cached: bool) -> DiffSet {
    if cached {
        return captured(out, truncated);
    }
    let mut files: Vec<FileDiff> = Vec::new();
    for range in file_ranges(out) {
        let cut = truncated && range.end == out.len();
        let raw = out.slice(range);
        if cut {
            // Until the next header identifies a different path, defer the marker with the cut patch.
            if let Some(marker) = files.last()
                && marker.is_unmerged_marker()
                && is_file_start(&raw)
                && memchr(b'\n', &raw)
                    .is_none_or(|end| parse_section(raw.slice(..=end), false).path == marker.path)
            {
                files.pop();
            }
            break;
        }
        if let Some(path) = raw.strip_prefix(UNMERGED_PATH) {
            // Git writes the path verbatim, including any quotes or embedded newlines.
            let mut file = FileDiff::empty(RepoPath::from_bytes(trim_newline(path)));
            file.raw = raw;
            file.status = FileStatus::Unmerged;
            file.combined = true;
            files.push(file);
            continue;
        }
        // When our side exists, Git can follow the marker with a patch for that path.
        let mut file = parse_file(raw);
        if let Some(marker) = files.last_mut()
            && marker.is_unmerged_marker()
            && marker.path == file.path
        {
            file.status = FileStatus::Unmerged;
            file.combined = true;
            *marker = file;
        } else {
            files.push(file);
        }
    }
    DiffSet { files, truncated }
}

fn sections(out: &[u8]) -> impl Iterator<Item = Range<usize>> + '_ {
    file_ranges(out).filter(|range| !out[range.clone()].starts_with(UNMERGED_PATH))
}

fn file_ranges(out: &[u8]) -> impl Iterator<Item = Range<usize>> + '_ {
    let starts: Vec<usize> = Lines::new(out)
        .filter(|(_, line)| is_file_start(line) || line.starts_with(UNMERGED_PATH))
        .map(|(at, _)| at)
        .collect();
    let ends: Vec<usize> = starts.iter().skip(1).copied().chain([out.len()]).collect();
    starts.into_iter().zip(ends).map(|(start, end)| start..end)
}

fn is_file_start(line: &[u8]) -> bool {
    line.starts_with(b"diff --git ")
        || line.starts_with(b"diff --cc ")
        || line.starts_with(b"diff --combined ")
}

/// The length of the longest prefix [`is_file_start`] tests for.
const FILE_START_MAX: usize = b"diff --combined ".len();

struct Lines<'a> {
    rest: &'a [u8],
    at: usize,
}

impl<'a> Lines<'a> {
    fn new(text: &'a [u8]) -> Self {
        Self { rest: text, at: 0 }
    }
}

impl<'a> Iterator for Lines<'a> {
    type Item = (usize, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let end = memchr(b'\n', self.rest).map_or(self.rest.len(), |nl| nl + 1);
        let (line, rest) = self.rest.split_at(end);
        let at = self.at;
        self.rest = rest;
        self.at += end;
        Some((at, line))
    }
}

struct Cursor<'a> {
    raw: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<&'a [u8]> {
        (self.at < self.raw.len()).then(|| {
            let rest = &self.raw[self.at..];
            &rest[..memchr(b'\n', rest).map_or(rest.len(), |nl| nl + 1)]
        })
    }

    fn advance(&mut self, line: &[u8]) -> Range<usize> {
        let start = self.at;
        self.at += line.len();
        start..self.at
    }
}

/// The files a diff or a patch names (both names of a rename), read from the file headers alone.
pub fn named_files(out: &Bytes) -> Vec<RepoPath> {
    let mut files = Vec::new();
    for range in sections(out) {
        let file = parse_section(out.slice(range), false);
        files.extend(file.orig);
        files.push(file.path);
    }
    files
}

pub fn parse_file(raw: Bytes) -> FileDiff {
    parse_section(raw, true)
}

/// A line log has no terminator between the final patch and the next commit id.
/// Unlike a display diff, it cannot ignore bytes outside the declared hunks.
pub(super) fn complete_line_patch(patch: &Bytes) -> bool {
    sections(patch).all(|range| parse_file(patch.slice(range)).complete_hunks())
}

impl FileDiff {
    pub(crate) fn complete_hunks(&self) -> bool {
        let mut at = self.header.last().map_or(0, |line| line.end);
        for hunk in &self.hunks {
            if hunk.span.start != at || !self.hunk_text(hunk).ends_with(b"\n") {
                return false;
            }
            let (mut old, mut new) = (0, 0);
            for line in self.hunk_lines(hunk) {
                match line.kind {
                    LineKind::Context => {
                        old += 1;
                        new += 1;
                    }
                    LineKind::Removed => old += 1,
                    LineKind::Added => new += 1,
                    LineKind::NoNewline if line.text == b"\\ No newline at end of file" => {}
                    LineKind::NoNewline => return false,
                }
            }
            if (old, new) != (hunk.old.1, hunk.new.1) || old == 0 && new == 0 {
                return false;
            }
            at = hunk.span.end;
        }
        !self.hunks.is_empty() && self.raw[at..].iter().all(|&b| b == b'\n')
    }
}

fn parse_section(raw: Bytes, with_hunks: bool) -> FileDiff {
    let mut file = FileDiff::empty(RepoPath::from_bytes(b""));
    file.raw = raw.clone();
    let mut cursor = Cursor { raw: &raw, at: 0 };
    let Some(first) = cursor.peek() else {
        return file;
    };
    let range = cursor.advance(first);
    file.header.push(range);
    let first = trim_newline(first);
    if let Some(rest) = first.strip_prefix(b"diff --git ") {
        file.path = RepoPath::from_bytes(&git_line_path(rest));
    } else {
        file.combined = true;
        file.status = FileStatus::Unmerged;
        let rest = first.splitn(3, |&b| b == b' ').nth(2).unwrap_or_default();
        file.path = RepoPath::from_bytes(&quoted_path::decode(rest));
    }
    extended_headers(&mut file, &mut cursor);
    if with_hunks && !file.binary {
        hunks(&mut file, &mut cursor);
    }
    if file.orig.as_ref() == Some(&file.path) {
        file.orig = None;
    }
    file
}

fn trim_newline(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n").unwrap_or(line)
}

/// Paths can contain spaces. With `--no-prefix` the names match at the midpoint
/// unless a rename or copy supplies its own headers.
fn git_line_path(rest: &[u8]) -> Vec<u8> {
    if let Some((first, used)) = quoted_path::unquote(rest) {
        let second = rest.get(used + 1..).unwrap_or_default();
        return match quoted_path::unquote(second) {
            Some((second, _)) => second,
            None if !second.is_empty() => second.to_vec(),
            None => first,
        };
    }
    let half = rest.len() / 2;
    if rest.len() % 2 == 1 && rest[half] == b' ' && rest[..half] == rest[half + 1..] {
        return rest[..half].to_vec();
    }
    match memchr(b' ', rest) {
        Some(space) => rest[space + 1..].to_vec(),
        None => rest.to_vec(),
    }
}

fn extended_headers(file: &mut FileDiff, cursor: &mut Cursor<'_>) {
    while let Some(line) = cursor.peek() {
        if line.starts_with(b"@@") || is_file_start(line) {
            break;
        }
        let text = trim_newline(line);
        if let Some(old) = text.strip_prefix(b"old mode ") {
            if let Some(next) = second_line(cursor, line, b"new mode ") {
                file.old_mode = octal(old);
                file.new_mode = octal(trim_newline(next).strip_prefix(b"new mode ").unwrap_or_default());
                file.modes = Some(pair(cursor, line, next));
                continue;
            }
        } else if let Some(from) = text.strip_prefix(b"rename from ") {
            if let Some(next) = second_line(cursor, line, b"rename to ") {
                file.orig = Some(RepoPath::from_bytes(&quoted_path::decode(from)));
                let to = trim_newline(next).strip_prefix(b"rename to ").unwrap_or_default();
                file.path = RepoPath::from_bytes(&quoted_path::decode(to));
                file.status = FileStatus::Renamed;
                file.rename = Some(pair(cursor, line, next));
                continue;
            }
        } else {
            header_line(file, text);
        }
        let range = cursor.advance(line);
        if text.starts_with(b"--- ") {
            file.minus_line = Some(file.header.len());
        }
        file.header.push(range);
        if text == b"GIT binary patch" {
            break;
        }
    }
}

fn second_line<'a>(cursor: &Cursor<'a>, first: &[u8], prefix: &[u8]) -> Option<&'a [u8]> {
    let after = Cursor {
        raw: cursor.raw,
        at: cursor.at + first.len(),
    };
    after.peek().filter(|next| next.starts_with(prefix))
}

fn pair(cursor: &mut Cursor<'_>, first: &[u8], second: &[u8]) -> Range<usize> {
    let start = cursor.advance(first).start;
    let end = cursor.advance(second).end;
    start..end
}

fn header_line(file: &mut FileDiff, text: &[u8]) {
    if let Some(mode) = text.strip_prefix(b"deleted file mode ") {
        file.status = FileStatus::Deleted;
        file.old_mode = octal(mode);
    } else if let Some(mode) = text.strip_prefix(b"new file mode ") {
        file.status = FileStatus::New;
        file.new_mode = octal(mode);
    } else if let Some(index) = text.strip_prefix(b"index ")
        && let Some(space) = memchr(b' ', index)
    {
        // Git puts the mode after the two blob ids when it stayed the same.
        file.old_mode = octal(&index[space + 1..]);
        file.new_mode = file.old_mode;
    } else if let Some(from) = text.strip_prefix(b"copy from ") {
        file.orig = Some(RepoPath::from_bytes(&quoted_path::decode(from)));
        file.status = FileStatus::Copied;
    } else if let Some(to) = text.strip_prefix(b"copy to ") {
        file.path = RepoPath::from_bytes(&quoted_path::decode(to));
    } else if let Some(score) = text.strip_prefix(b"similarity index ") {
        file.similarity = std::str::from_utf8(score)
            .ok()
            .and_then(|s| s.trim_end_matches('%').parse().ok());
    } else if let Some(old) = text.strip_prefix(b"--- ") {
        let old = header_path(old);
        if old != b"/dev/null" {
            file.orig = file.orig.take().or_else(|| Some(RepoPath::from_bytes(&old)));
        }
    } else if let Some(new) = text.strip_prefix(b"+++ ") {
        let new = header_path(new);
        if new != b"/dev/null" && file.status != FileStatus::Renamed && file.status != FileStatus::Copied {
            file.path = RepoPath::from_bytes(&new);
        }
    } else if text.starts_with(b"Binary files ") || text == b"GIT binary patch" {
        file.binary = true;
    }
}

/// Git appends a tab to a name containing spaces.
fn header_path(raw: &[u8]) -> Vec<u8> {
    let raw = raw.strip_suffix(b"\t").unwrap_or(raw);
    quoted_path::decode(raw).into_owned()
}

fn octal(digits: &[u8]) -> Option<u32> {
    std::str::from_utf8(digits)
        .ok()
        .and_then(|d| u32::from_str_radix(d.trim(), 8).ok())
}

fn hunks(file: &mut FileDiff, cursor: &mut Cursor<'_>) {
    while let Some(line) = cursor.peek() {
        if !line.starts_with(b"@@") {
            // Nothing else follows hunks in git's output; skip what a caller's options added.
            cursor.advance(line);
            continue;
        }
        let start = cursor.advance(line).start;
        let header_len = line.len();
        let HunkHeader { old, new, heading } = hunk_header(trim_newline(line));
        let mut new_left = new.1;
        while let Some(body) = cursor.peek() {
            // With diff.suppressBlankEmpty a bare newline is context until the new side is complete.
            match body.first() {
                Some(b'\n') if new_left == 0 => break,
                Some(b' ' | b'+' | b'\n') => new_left = new_left.saturating_sub(1),
                Some(b'-' | b'\\') => {}
                _ => break,
            }
            cursor.advance(body);
        }
        let heading = heading.map_or(start + header_len..start + header_len, |r| {
            start + r.start..start + r.end
        });
        file.hunks.push(Hunk {
            span: start..cursor.at,
            header_len,
            heading,
            old,
            new,
        });
    }
}

struct HunkHeader {
    old: (u32, u32),
    new: (u32, u32),
    heading: Option<Range<usize>>,
}

/// For combined diffs, use the first parent's range.
fn hunk_header(line: &[u8]) -> HunkHeader {
    let ats = line.iter().take_while(|&&b| b == b'@').count();
    let close = closing_run(&line[ats..], ats).map(|at| ats + at);
    let inner = &line[ats..close.unwrap_or(line.len())];
    let mut old = (0, 0);
    let mut new = (0, 0);
    let mut seen_old = false;
    for range in inner.split(|&b| b == b' ') {
        match range.split_first() {
            Some((b'-', spec)) if !seen_old => {
                old = range_spec(spec);
                seen_old = true;
            }
            Some((b'+', spec)) => new = range_spec(spec),
            _ => {}
        }
    }
    let heading = close
        .map(|at| at + ats + 1)
        .filter(|&start| start <= line.len())
        .map(|start| start..line.len());
    HunkHeader { old, new, heading }
}

fn closing_run(text: &[u8], ats: usize) -> Option<usize> {
    let mut i = 0;
    while i < text.len() {
        if text[i] == b'@' {
            let run = text[i..].iter().take_while(|&&b| b == b'@').count();
            if run >= ats {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

/// An omitted count in `start,count` means one line.
fn range_spec(spec: &[u8]) -> (u32, u32) {
    let number = |digits: &[u8]| {
        std::str::from_utf8(digits)
            .ok()
            .and_then(|d| d.parse().ok())
            .unwrap_or(0)
    };
    match memchr(b',', spec) {
        Some(comma) => (number(&spec[..comma]), number(&spec[comma + 1..])),
        None => (number(spec), 1),
    }
}

/// Split only at file boundaries so staging never gets a partial patch.
#[derive(Debug, Default)]
pub struct DiffSplitter {
    pub(crate) protected: HashSet<RepoPath>,
    /// Byte budget for a bounded view.
    remaining: Option<usize>,
    pending: BytesMut,
    truncated: bool,
    /// Resume the newline search at `scanned - 1`. Zero marks the start of a line.
    /// Rescanning long lines on every chunk would take quadratic time.
    scanned: usize,
    started: bool,
}

impl DiffSplitter {
    pub(crate) fn with_limit(remaining: Option<usize>) -> Self {
        Self {
            remaining,
            ..Self::default()
        }
    }

    pub(crate) fn limit_reached(&self) -> bool {
        self.remaining.is_some() && self.truncated
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        let Some(left) = self.remaining else {
            return self.push_limited(chunk, crate::cli::OUTPUT_LIMIT);
        };
        let used = left.min(chunk.len());
        let files = self.push_limited(&chunk[..used], crate::cli::OUTPUT_LIMIT);
        self.remaining = Some(left - used);
        if used < chunk.len() {
            self.truncated = true;
            self.pending = BytesMut::new();
        }
        files
    }

    fn push_limited(&mut self, chunk: &[u8], limit: usize) -> Vec<Bytes> {
        if self.truncated {
            return Vec::new();
        }
        self.pending.extend_from_slice(chunk);
        let mut done = Vec::new();
        while let Some(start) = self.next_start() {
            if start > limit {
                break;
            }
            if self.started && start > 0 {
                done.push(self.pending.split_to(start).freeze());
            } else {
                let _ = self.pending.split_to(start);
                self.started = true;
            }
            self.scanned = 1;
        }
        // Reserve enough lookahead for a split section header at the exact limit.
        if self.pending.len() > limit + FILE_START_MAX {
            self.truncated = true;
            self.pending = BytesMut::new();
        }
        done
    }

    /// At EOF a short suffix can no longer turn out to be the next file's header.
    pub(crate) fn truncated(&self) -> bool {
        self.truncated || self.pending.len() > crate::cli::OUTPUT_LIMIT
    }

    pub fn finish(mut self) -> Option<Bytes> {
        (self.started && !self.truncated() && !self.pending.is_empty()).then(|| self.pending.split().freeze())
    }

    fn next_start(&mut self) -> Option<usize> {
        loop {
            let at = self.next_line_start()?;
            let rest = &self.pending[at..];
            let full_line = memchr(b'\n', rest).is_some() || rest.len() >= FILE_START_MAX;
            if !full_line {
                self.scanned = at;
                return None;
            }
            if is_file_start(rest) && (at > 0 || !self.started) {
                return Some(at);
            }
            self.scanned = at + 1;
        }
    }

    fn next_line_start(&mut self) -> Option<usize> {
        if self.scanned == 0 {
            return (!self.pending.is_empty()).then_some(0);
        }
        let from = self.scanned - 1;
        let Some(nl) = self.pending.get(from..).and_then(|rest| memchr(b'\n', rest)) else {
            self.scanned = self.pending.len().max(from) + 1;
            return None;
        };
        let at = from + nl + 1;
        if at < self.pending.len() {
            Some(at)
        } else {
            // Revisit the final newline when the next chunk arrives.
            self.scanned = at;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hunk_keeps_its_place_on_the_unchanged_side() {
        let diff = |blobs: &str, hunks: &str| {
            let head = format!("diff --git a a\nindex {blobs} 100644\n--- a\n+++ a\n");
            parse(&Bytes::from(format!("{head}{hunks}")))
        };
        let shown = diff("1111..2222", "@@ -5 +5 @@\n-c\n+d\n");
        let file = &shown.files[0];
        let found = |ids, hunks| diff(ids, hunks).same_hunks(file, &[0]);
        assert_eq!(found("1111..3333", "@@ -5 +8 @@\n-c\n+d\n"), Some((0, vec![0])));
        assert_eq!(found("3333..2222", "@@ -8 +5 @@\n-c\n+d\n"), Some((0, vec![0])));
        assert_eq!(found("1111..3333", "@@ -8 +8 @@\n-c\n+d\n"), None);
        assert_eq!(found("3333..4444", "@@ -5 +5 @@\n-c\n+d\n"), None);
        assert_eq!(found("1111..3333", "@@ -5 +5 @@\n-c\n+e\n"), None);
        let twins = "@@ -5 +5 @@\n-c\n+d\n@@ -9 +9 @@\n-c\n+d\n";
        let before = diff("1111..2222", twins);
        assert_eq!(diff("1111..3333", twins).same_hunks(&before.files[0], &[0]), None);
        assert_eq!(found("1111..3333", twins), None);
    }

    const SAMPLE: &str = "\
diff --git a.txt a.txt
index bab081f..f61dc19 100644
--- a.txt
+++ a.txt
@@ -1,6 +1,6 @@
 line 1
 line 2
-line 3
+line 3 changed
 line 4
 line 5
 line 6
@@ -27,7 +27,7 @@ line 26
 line 27
 line 28
 line 29
-line 30
+line 30 changed
 line 31
 line 32
 line 33
diff --git script.sh script.sh
old mode 100644
new mode 100755
diff --git old.txt new name.txt
similarity index 90%
rename from old.txt
rename to new name.txt
index 1111111..2222222 100644
--- old.txt
+++ new name.txt\t
@@ -1,3 +1,3 @@
 a
-b
+B
 c
diff --git gone.txt gone.txt
deleted file mode 100644
index 3333333..0000000
--- gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git \"\\303\\244.bin\" \"\\303\\244.bin\"
new file mode 100644
index 0000000..4444444
Binary files /dev/null and \"\\303\\244.bin\" differ
diff --git last.txt last.txt
index 5555555..6666666 100644
--- last.txt
+++ last.txt
@@ -1 +1 @@
-old
\\ No newline at end of file
+new
\\ No newline at end of file
";

    fn sample() -> DiffSet {
        parse(&Bytes::from_static(SAMPLE.as_bytes()))
    }

    #[test]
    fn deletions_binaries_and_missing_newlines() {
        let diff = sample();
        let gone = &diff.files[3];
        assert_eq!(
            (gone.status, gone.old_mode),
            (FileStatus::Deleted, Some(0o100644))
        );
        assert_eq!((gone.hunks[0].old, gone.hunks[0].new), ((1, 1), (0, 0)));
        let binary = &diff.files[4];
        assert!(binary.binary && binary.hunks.is_empty());
        assert_eq!(binary.status, FileStatus::New);
        let last = &diff.files[5];
        let kinds: Vec<LineKind> = last.hunk_lines(&last.hunks[0]).map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            [
                LineKind::Removed,
                LineKind::NoNewline,
                LineKind::Added,
                LineKind::NoNewline
            ]
        );
    }

    const CONFLICT: &str = "\
diff --cc src/main.rs
index e3d3209,152ad9f..0000000
--- a/src/main.rs
+++ b/src/main.rs
@@@ -1,3 -1,3 +1,9 @@@
  fn main() {
++<<<<<<< HEAD
 +    println!(\"bbbbb, world!\");
++||||||| e750c4d
++    println!(\"Hello, world!\");
++=======
+     println!(\"aaaaa, world!\");
++>>>>>>> new_feature
  }
";

    #[test]
    fn combined_diff_markers_use_the_opening_width() {
        use ConflictPart::{Marker, Ours, Theirs};
        let mut scan = ConflictScan::default();
        let mut added = |line: &[u8]| scan.line(LineKind::Added, line);
        assert_eq!(added(b"<<< ours"), Some(Marker));
        assert_eq!(added(b"======="), Some(Ours));
        assert_eq!(added(b"==="), Some(Marker));
        assert_eq!(added(b">>>>>>> theirs"), Some(Theirs));
        assert_eq!(added(b">>> theirs"), Some(Marker));
    }

    #[test]
    fn a_combined_diffs_lines_take_their_kind_from_every_column_as_magit_paints_them() {
        use ConflictPart::{Base, Marker, Ours, Theirs};
        use LineKind::{Added, Context, Removed};
        let diff = parse(&Bytes::from_static(CONFLICT.as_bytes()));
        let file = &diff.files[0];
        let lines: Vec<(LineKind, Option<ConflictPart>, &str)> = file
            .hunk_lines(&file.hunks[0])
            .map(|l| (l.kind, l.conflict, std::str::from_utf8(l.code).expect("text")))
            .collect();
        assert_eq!(
            lines,
            [
                (Context, None, "fn main() {"),
                (Added, Some(Marker), "<<<<<<< HEAD"),
                (Added, Some(Ours), "    println!(\"bbbbb, world!\");"),
                (Added, Some(Marker), "||||||| e750c4d"),
                (Added, Some(Base), "    println!(\"Hello, world!\");"),
                (Added, Some(Marker), "======="),
                (Added, Some(Theirs), "    println!(\"aaaaa, world!\");"),
                (Added, Some(Marker), ">>>>>>> new_feature"),
                (Context, None, "}"),
            ]
        );
        assert_eq!(file.prefix_columns(&file.hunks[0]), 2);
        // The diffstat counts against the first parent, as `git show --cc --stat` does.
        assert_eq!(crate::diff_model::stat_of(file), (6, 0));
        let merge = CONFLICT
            .replace("++||||||| e750c4d\n++    println!(\"Hello, world!\");\n", "")
            .replace("+1,9", "+1,7");
        let diff = parse(&Bytes::from(merge));
        let file = &diff.files[0];
        let parts: Vec<_> = file.hunk_lines(&file.hunks[0]).map(|l| l.conflict).collect();
        let marker = Some(Marker);
        assert_eq!(
            parts,
            [None, marker, Some(Ours), marker, Some(Theirs), marker, None]
        );
        let resolved = "diff --cc a.rs\nindex 1,2..3\n@@@ -1,2 -1,2 +1,2 @@@\n- a\n -b\n+ c\n +d\n++e\n  f\n";
        let diff = parse(&Bytes::from_static(resolved.as_bytes()));
        let file = &diff.files[0];
        let kinds: Vec<_> = file
            .hunk_lines(&file.hunks[0])
            .map(|l| (l.kind, l.code))
            .collect();
        let code: [&[u8]; 6] = [b"a", b"b", b"c", b"d", b"e", b"f"];
        let want: Vec<_> = [Removed, Removed, Added, Added, Added, Context]
            .into_iter()
            .zip(code)
            .collect();
        assert_eq!(kinds, want);
        assert_eq!(crate::diff_model::stat_of(file), (2, 1));
    }

    #[test]
    fn blank_context_without_a_prefix_belongs_to_the_hunk_but_a_separator_does_not() {
        use LineKind::{Added, Context, Removed};
        let file = parse_file(Bytes::from_static(
            b"diff --git a a\n--- a\n+++ a\n@@ -1,3 +1,3 @@\n-old\n+new\n\n last\n\n",
        ));
        let lines: Vec<_> = file
            .hunk_lines(&file.hunks[0])
            .map(|l| (l.kind, l.code))
            .collect();
        assert_eq!(
            lines,
            [
                (Removed, &b"old"[..]),
                (Added, b"new"),
                (Context, b""),
                (Context, b"last")
            ]
        );
    }

    #[test]
    fn a_split_stream_gives_the_same_files() {
        let whole = sample();
        for size in [1, 3, 7, 64, 4096] {
            let mut splitter = DiffSplitter::default();
            let mut files = Vec::new();
            let preamble = b"some preamble\n";
            for chunk in preamble
                .iter()
                .chain(SAMPLE.as_bytes())
                .copied()
                .collect::<Vec<_>>()
                .chunks(size)
            {
                files.extend(splitter.push(chunk).into_iter().map(parse_file));
            }
            files.extend(splitter.finish().map(parse_file));
            assert_eq!(files, whole.files, "chunks of {size}");
        }
    }

    #[test]
    fn oversized_file_drops_the_partial_patch_and_marks_the_stream() {
        let mut splitter = DiffSplitter::default();
        let done = splitter.push_limited(b"diff --git a a\n-a\ndiff --git b b\n-", 24);
        assert_eq!(done.len(), 1);
        assert!(splitter.push_limited(&[b'x'; 48], 24).is_empty());
        assert!(splitter.truncated && splitter.pending.is_empty());
        assert!(splitter.push_limited(b"anything else\n", 24).is_empty());
        assert!(splitter.finish().is_none());
    }
}
