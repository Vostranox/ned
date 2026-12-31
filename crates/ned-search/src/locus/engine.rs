// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Parse tool output in priority order. Matches overlapping an earlier claim are skipped.
//! A rule with an unmatched file group claims nothing. Only rules without a file group inherit one.
//! Reparse the tail across chunks to catch multiline messages. Unbounded matches can be
//! missed across cuts if their prefixes exceed the byte limit.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use regex::{Captures, Regex};

use super::dirstack::{DirChange, DirStack};
use super::rule::{ColumnSource, LocusFace, Role, Rule, RuleId, RuleSet, Severity};
use crate::regex::next_char;

/// Ignore errors about the shell itself, such as `command not found`.
#[expect(clippy::expect_used, reason = "a constant pattern; the unit tests compile it")]
static SHELL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/bin/[a-z]*sh\z").expect("shell regex"));

const PIECE: usize = 8 << 10;

/// Bound rescanning when a multiline rule can absorb the rest of a build log.
const MAX_PREFIX_BYTES: usize = 1 << 20;

/// An unfinished line could accumulate arbitrarily many directory reports.
const MAX_REPORTS: usize = 1024;

/// Where one rule's matches can start: `start..pieces_end`; they end by `end`.
#[derive(Clone, Copy, Debug)]
struct Region {
    start: usize,
    pieces_end: usize,
    end: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EndColumn {
    /// The column after the last one, in the rule's unit.
    At(u32),
    LineEnd,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct LocusSpans {
    pub whole: Range<usize>,
    pub file: Option<Range<usize>>,
    pub line: Option<Range<usize>>,
    pub col: Option<Range<usize>>,
    pub end_line: Option<Range<usize>>,
    pub end_col: Option<Range<usize>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Locus {
    /// The clickable span (the rule's link group, else the whole match); offsets in the output.
    pub span: Range<usize>,
    pub rule: RuleId,
    pub file: Option<Arc<str>>,
    /// Inherit the directory along with the preceding message's file.
    pub dir: Option<Arc<str>>,
    /// The directory reported by the terminal at the filename, inherited with the file.
    pub reported_dir: Option<Arc<Path>>,
    /// The 1-based line.
    pub line: Option<u32>,
    /// The column, as printed (its unit: [`super::columns::unit`]).
    pub col: Option<u32>,
    pub end_line: Option<u32>,
    pub end_col: Option<EndColumn>,
    pub severity: Severity,
    pub spans: LocusSpans,
    pub highlights: Vec<(Range<usize>, LocusFace)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settled {
    pub loci: Vec<Locus>,
    pub dirs: Vec<DirChange>,
}

#[derive(Clone, Debug, Default)]
struct FileRef {
    file: Option<Arc<str>>,
    dir: Option<Arc<str>>,
    reported_dir: Option<Arc<Path>>,
}

impl From<&Locus> for FileRef {
    fn from(locus: &Locus) -> Self {
        Self {
            file: locus.file.clone(),
            dir: locus.dir.clone(),
            reported_dir: locus.reported_dir.clone(),
        }
    }
}

#[derive(Clone, Debug)]
struct Previous {
    end: usize,
    file: FileRef,
}

#[derive(Debug)]
pub struct LocusParser {
    rules: Arc<RuleSet>,
    /// The unsettled output: from `base` (a line start) to the end of what was fed.
    text: String,
    base: usize,
    /// The offset after the last line feed fed.
    complete: usize,
    dirs: DirStack,
    /// Terminal directory changes by output byte, outside the text matched by the rules.
    reported: VecDeque<(usize, Arc<Path>)>,
    /// Keep these in output order so `previous_file` can binary-search their ends.
    pending_dirs: Vec<DirChange>,
    /// Per rule, the settled message that ends last.
    previous: Vec<Option<Previous>>,
    previous_dir: Option<usize>,
}

enum Cut {
    Streaming,
    Quiet,
    End,
}

impl LocusParser {
    pub fn new(rules: Arc<RuleSet>) -> LocusParser {
        let previous = vec![None; rules.rules().len()];
        LocusParser {
            rules,
            text: String::new(),
            base: 0,
            complete: 0,
            dirs: DirStack::default(),
            reported: VecDeque::new(),
            pending_dirs: Vec::new(),
            previous,
            previous_dir: None,
        }
    }

    /// Records a terminal directory change before feeding the text at output byte `at`.
    pub fn report_directory(&mut self, at: usize, dir: PathBuf) {
        // Preserve the oldest reports for the pending first line when the limit is reached.
        if self.reported.back().is_some_and(|(last, _)| *last == at) || self.reported.len() >= MAX_REPORTS {
            self.reported.pop_back();
        }
        self.reported.push_back((at, dir.into()));
    }

    /// Erasing an unfinished line also erases reports after its first byte.
    pub fn clear_reports_after(&mut self, at: usize) {
        while self.reported.back().is_some_and(|(pos, _)| *pos > at) {
            self.reported.pop_back();
        }
    }

    pub fn rules(&self) -> &Arc<RuleSet> {
        &self.rules
    }

    /// Keep a tail for multiline messages until more output, a pause or the end of the build.
    pub fn feed(&mut self, chunk: &str) -> Settled {
        let before = self.text.len();
        self.text.push_str(chunk);
        // Only the new chunk can complete a line: a long line still arriving is not scanned again.
        let Some(last_lf) = chunk.rfind('\n') else {
            return Settled::default();
        };
        let complete = self.base + before + last_lf + 1;
        if self.rules.directories {
            self.scan_directories(complete);
        }
        self.complete = complete;
        self.settle(Cut::Streaming)
    }

    pub fn has_unsettled_lines(&self) -> bool {
        self.complete > self.base
    }

    /// Publish complete lines except a suffix that could become a multiline match.
    pub fn settle_quiet(&mut self) -> Settled {
        self.settle(Cut::Quiet)
    }

    /// Parses the rest, a last line without line feed included, and settles everything.
    pub fn finish(&mut self) -> Settled {
        let end = self.base + self.text.len();
        if self.rules.directories {
            self.scan_directories(end);
        }
        self.complete = end;
        self.settle(Cut::End)
    }

    /// A reference cannot inherit a file across the gap. The directory stack still applies.
    pub fn skip_to(&mut self, next_line: usize) -> Settled {
        let settled = self.finish();
        self.previous.fill(None);
        self.base = self.base.max(next_line);
        self.complete = self.base;
        settled
    }

    pub fn parse(rules: Arc<RuleSet>, output: &str) -> Settled {
        let mut parser = LocusParser::new(rules);
        let mut settled = parser.feed(output);
        let rest = parser.finish();
        settled.loci.extend(rest.loci);
        settled.dirs.extend(rest.dirs);
        settled
    }

    fn scan_directories(&mut self, end: usize) {
        let from = self.complete - self.base;
        let lines = &self.text[from..end - self.base];
        let mut at = self.complete;
        for line in lines.split_inclusive('\n') {
            if let Some(change) = self.dirs.scan(line.trim_end_matches('\n'), at) {
                self.pending_dirs.push(change);
            }
            at += line.len();
        }
    }

    fn settle(&mut self, cut: Cut) -> Settled {
        let window_len = self.complete - self.base;
        let (mut loci, matches) = self.parse_window(window_len);
        let frontier = match cut {
            Cut::End => self.complete,
            Cut::Streaming => self.frontier(&matches, self.rules.tail_lines),
            Cut::Quiet => self.frontier(&matches, 0),
        };
        loci.retain(|l| l.spans.whole.start < frontier);
        loci.sort_by_key(|l| l.span.start);
        for locus in &loci {
            let slot = &mut self.previous[usize::from(locus.rule)];
            if slot.as_ref().is_none_or(|p| p.end <= locus.span.end) {
                *slot = Some(Previous {
                    end: locus.span.end,
                    file: FileRef::from(locus),
                });
            }
        }
        let split = self.pending_dirs.partition_point(|d| d.span.start < frontier);
        let dirs: Vec<DirChange> = self.pending_dirs.drain(..split).collect();
        if let Some(last) = dirs.last() {
            self.previous_dir = Some(last.span.end);
        }
        self.text.drain(..frontier - self.base);
        self.base = frontier;
        self.dirs.prune(frontier);
        // Settled filenames retain their own directory for later rules without a file.
        while self.reported.get(1).is_some_and(|(at, _)| *at <= frontier) {
            self.reported.pop_front();
        }
        Settled { loci, dirs }
    }

    /// Keep the cut at a line start and move it back until no match straddles it.
    fn frontier(&self, matches: &[Range<usize>], tail: usize) -> usize {
        let window = &self.text[..self.complete - self.base];
        let mut candidate = if tail == 0 {
            self.complete
        } else {
            window
                .rmatch_indices('\n')
                .nth(tail)
                .map_or(self.base, |(i, _)| self.base + i + 1)
        };
        // Search from a line boundary within the limit. An older unfinished match must
        // neither pin the window nor hide a more recent prefix.
        let from = if window.len() > MAX_PREFIX_BYTES {
            line_end_after(window, window.len() - MAX_PREFIX_BYTES - 1)
        } else {
            0
        };
        let prefix = if tail == 0 {
            RuleSet::quiet_start
        } else {
            RuleSet::partial_start
        };
        if candidate > self.base + from
            && let Some(start) = prefix(&self.rules, &window[from..])
        {
            candidate = candidate.min(self.line_start(self.base + from + start));
        }
        loop {
            let straddling = matches
                .iter()
                .filter(|m| m.start < candidate && candidate < m.end)
                .map(|m| m.start)
                .min();
            match straddling {
                Some(start) => candidate = self.line_start(start),
                None => return candidate,
            }
        }
    }

    fn line_start(&self, at: usize) -> usize {
        self.base + self.text[..at - self.base].rfind('\n').map_or(0, |i| i + 1)
    }

    /// Include skipped matches in the spans used to choose the next window boundary.
    fn parse_window(&self, len: usize) -> (Vec<Locus>, Vec<Range<usize>>) {
        let window = &self.text[..len];
        let mut claimed = Claims::default();
        for dir in &self.pending_dirs {
            claimed.claim(dir.span.start - self.base..dir.span.end - self.base);
        }
        let settled = self.settled_files();
        let mut loci = WindowLoci::default();
        let mut matches = Vec::new();
        for (id, regions) in (0..=RuleId::MAX).zip(self.candidates(window)) {
            let rule = &self.rules.rules()[usize::from(id)];
            let mut at = 0;
            for region in regions {
                let hay = &window[..region.end];
                let mut pos = at.max(region.start);
                while let Some(found) = rule.regex.find_at(hay, pos) {
                    if found.start() >= region.pieces_end {
                        break;
                    }
                    pos = if found.is_empty() {
                        next_char(hay.as_bytes(), found.end())
                    } else {
                        found.end()
                    };
                    at = pos;
                    matches.push(self.base + found.start()..self.base + found.end());
                    if claimed.overlaps(found.range()) {
                        continue;
                    }
                    let Some(caps) = rule.regex.captures_at(hay, found.start()) else {
                        continue;
                    };
                    if let Some(locus) = self.message(rule, id, &caps, &loci, &settled) {
                        claimed.claim(locus.span.start - self.base..locus.span.end - self.base);
                        loci.push(locus);
                    }
                    if pos > hay.len() {
                        break;
                    }
                }
            }
        }
        (loci.loci, matches)
    }

    /// Per rule, the settled message that ends last among those of the rules up to it (ties go to the
    /// later rule).
    fn settled_files(&self) -> Vec<Option<&Previous>> {
        let mut best: Option<&Previous> = None;
        self.previous
            .iter()
            .map(|previous| {
                if let Some(p) = previous
                    && best.is_none_or(|b| b.end <= p.end)
                {
                    best = Some(p);
                }
                best
            })
            .collect()
    }

    /// Use `RegexSet` to skip pieces that cannot match a rule. Include trailing lines so
    /// matches spanning pieces remain visible.
    fn candidates(&self, window: &str) -> Vec<Vec<Region>> {
        let mut regions: Vec<Vec<Region>> = vec![Vec::new(); self.rules.rules().len()];
        let mut start = 0;
        while start < window.len() {
            let mut pieces_end = line_end_after(window, start + PIECE);
            let mut end = lines_after(window, pieces_end, self.rules.tail_lines);
            // The byte limit applies before rounding up to a whole line and adding the tail.
            let limit = start + MAX_PREFIX_BYTES;
            while end < window.len()
                && let Some(at) = self
                    .rules
                    .partial_start(&window[start..end])
                    .filter(|&at| start + at < pieces_end)
            {
                if pieces_end >= limit {
                    // Give each later unfinished message its own byte allowance in the next region.
                    // A prefix open since the first line has already used its allowance.
                    let mut open = start + at;
                    let mut line = start + window[start..open].rfind('\n').map_or(0, |i| i + 1);
                    if line == start
                        && let Some(next) = window[open..pieces_end].find('\n').map(|i| open + i + 1)
                        && let Some(later) = self
                            .rules
                            .partial_start(&window[next..end])
                            .filter(|&at| next + at < pieces_end)
                    {
                        open = next + later;
                        line = next + window[next..open].rfind('\n').map_or(0, |i| i + 1);
                    }
                    if line > start {
                        pieces_end = line;
                    }
                    break;
                }
                let doubled = pieces_end + (pieces_end - start);
                pieces_end = line_end_after(window, doubled.min(limit));
                end = lines_after(window, pieces_end, self.rules.tail_lines);
            }
            for index in self.rules.set.matches(&window[start..end]).iter() {
                match regions[index].last_mut() {
                    Some(last) if last.pieces_end == start => {
                        last.pieces_end = pieces_end;
                        last.end = end;
                    }
                    _ => regions[index].push(Region {
                        start,
                        pieces_end,
                        end,
                    }),
                }
            }
            start = pieces_end;
        }
        regions
    }

    fn message(
        &self,
        rule: &Rule,
        id: RuleId,
        caps: &Captures<'_>,
        loci: &WindowLoci,
        settled: &[Option<&Previous>],
    ) -> Option<Locus> {
        let base = self.base;
        let span = |m: regex::Match<'_>| base + m.start()..base + m.end();
        let whole = caps.get(0)?;
        let start = base + whole.start();
        let file_group = group(caps, &rule.file);
        let FileRef {
            file,
            dir,
            reported_dir,
        } = if rule.has_file() {
            let capture = file_group?;
            let file = capture.as_str();
            let absolute = file.starts_with('/') || file.starts_with('~');
            let dir = (!absolute).then(|| self.dirs.at(start)).flatten();
            let index = self
                .reported
                .partition_point(|(at, _)| *at <= base + capture.start());
            let reported_dir = index.checked_sub(1).map(|i| self.reported[i].1.clone());
            FileRef {
                file: Some(Arc::from(file)),
                dir,
                reported_dir,
            }
        } else {
            self.previous_file(id, start, loci, settled)
        };
        // A file-less rule's file passed this test with the message it comes from.
        if rule.has_file()
            && let Some(file) = &file
            && is_shell(file, dir.as_deref())
        {
            return None;
        }
        let number = |role: &Role| group(caps, role).and_then(|m| m.as_str().parse::<u32>().ok());
        let line = number(&rule.line);
        let mut end_line = number(&rule.eline);
        let col = match rule.spec().column {
            ColumnSource::Group => number(&rule.col),
            ColumnSource::CurrentColumn => Some(display_column(&self.text, whole.end())),
        };
        let end_col = match number(&rule.ecol) {
            Some(c) => Some(EndColumn::At(c.saturating_add(1))),
            None => end_line.map(|_| EndColumn::LineEnd),
        };
        if end_col.is_some() {
            end_line = end_line.or(line);
        }
        let severity = rule
            .spec()
            .severity
            .unwrap_or(if group(caps, &rule.warn).is_some() {
                Severity::Warning
            } else if group(caps, &rule.info).is_some() {
                Severity::Info
            } else {
                Severity::Error
            });
        let link = rule.link.and_then(|i| caps.get(i)).unwrap_or(whole);
        let highlights = rule
            .highlights
            .iter()
            .filter_map(|(g, face)| Some((span(g.map_or(Some(whole), |i| caps.get(i))?), *face)))
            .collect();
        Some(Locus {
            span: span(link),
            rule: id,
            file,
            dir,
            reported_dir,
            line,
            col,
            end_line,
            end_col,
            severity,
            spans: LocusSpans {
                whole: span(whole),
                file: file_group.map(span),
                line: group(caps, &rule.line).map(span),
                col: group(caps, &rule.col).map(span),
                end_line: group(caps, &rule.eline).map(span),
                end_col: group(caps, &rule.ecol).map(span),
            },
            highlights,
        })
    }

    /// Only rules processed so far can supply a file. A directory change breaks inheritance.
    fn previous_file(
        &self,
        id: RuleId,
        start: usize,
        loci: &WindowLoci,
        settled: &[Option<&Previous>],
    ) -> FileRef {
        let in_window = loci.last_ending_by(start);
        let settled = settled.get(usize::from(id)).copied().flatten();
        let dirs_before = self.pending_dirs.partition_point(|d| d.span.end <= start);
        let dir_end = dirs_before
            .checked_sub(1)
            .map(|i| self.pending_dirs[i].span.end)
            .or(self.previous_dir);
        let candidates = [
            in_window.map(|l| (l.span.end, Some(FileRef::from(l)))),
            settled.map(|p| (p.end, Some(p.file.clone()))),
            dir_end.map(|end| (end, None)),
        ];
        candidates
            .into_iter()
            .flatten()
            .max_by_key(|(end, _)| *end)
            .and_then(|(_, file)| file)
            .unwrap_or_default()
    }
}

fn is_shell(file: &str, dir: Option<&str>) -> bool {
    match dir {
        Some(dir) => SHELL.is_match(&format!("{dir}/{file}")),
        None => SHELL.is_match(file),
    }
}

fn line_end_after(text: &str, at: usize) -> usize {
    if at >= text.len() {
        return text.len();
    }
    memchr::memchr(b'\n', &text.as_bytes()[at..]).map_or(text.len(), |i| at + i + 1)
}

fn lines_after(text: &str, at: usize, lines: usize) -> usize {
    let bytes = text.as_bytes();
    let mut end = at;
    for _ in 0..lines {
        match memchr::memchr(b'\n', &bytes[end..]) {
            Some(i) => end += i + 1,
            None => return text.len(),
        }
    }
    end
}

fn group<'h>(caps: &Captures<'h>, role: &Role) -> Option<regex::Match<'h>> {
    role.iter().find_map(|&i| caps.get(i))
}

/// Claims are disjoint, so only the last claim starting before a range's end can overlap it.
#[derive(Debug, Default)]
struct Claims(BTreeMap<usize, usize>);

impl Claims {
    fn overlaps(&self, r: Range<usize>) -> bool {
        self.0
            .range(..r.end)
            .next_back()
            .is_some_and(|(_, &end)| end > r.start)
    }

    fn claim(&mut self, r: Range<usize>) {
        let end = self.0.entry(r.start).or_insert(r.end);
        *end = (*end).max(r.end);
    }
}

#[derive(Debug, Default)]
struct WindowLoci {
    loci: Vec<Locus>,
    by_end: BTreeMap<usize, usize>,
}

impl WindowLoci {
    fn push(&mut self, locus: Locus) {
        self.by_end.insert(locus.span.end, self.loci.len());
        self.loci.push(locus);
    }

    fn last_ending_by(&self, at: usize) -> Option<&Locus> {
        self.by_end.range(..=at).next_back().map(|(_, &i)| &self.loci[i])
    }
}

fn display_column(text: &str, at: usize) -> u32 {
    let line_start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let mut col = 0u32;
    for c in text[line_start..at].chars() {
        col = if c == '\t' { (col / 8 + 1) * 8 } else { col + 1 };
    }
    col
}

#[cfg(test)]
mod tests {
    use super::super::rule::{Origin, RuleSpec};
    use super::*;

    #[test]
    fn a_quiet_build_releases_complete_diagnostics_once() {
        let mut parser = LocusParser::new(RuleSet::builtin());
        parser.feed("x.c:2:7: error: missing\nCMake Error at build.txt:7 (call\n");
        let first = parser.settle_quiet();
        assert_eq!(first.loci.len(), 1);
        assert_eq!(first.loci[0].file.as_deref(), Some("x.c"));
        assert!(parser.has_unsettled_lines());
        assert!(parser.settle_quiet().loci.is_empty());
        parser.feed("  argument):\nerror: missing\n");
        let second = parser.settle_quiet();
        assert_eq!(second.loci.len(), 1);
        assert_eq!(second.loci[0].file.as_deref(), Some("build.txt"));
        parser.feed("  --> src/main.rs:8:2\nname.c:3:4: error: pending");
        let third = parser.settle_quiet();
        assert_eq!(third.loci.len(), 1);
        assert_eq!(third.loci[0].file.as_deref(), Some("src/main.rs"));
        assert!(!parser.has_unsettled_lines());
        assert_eq!(parser.finish().loci.len(), 1);
    }

    #[test]
    fn a_pause_in_a_traceback_or_a_partial_line_does_not_split_a_message() {
        let mut parser = LocusParser::new(RuleSet::builtin());
        parser.feed("  File \"job.py\", line 7,\n");
        assert!(parser.settle_quiet().loci.is_empty());
        parser.feed("Warning 1: detail\nmain.cpp(5,2): error");
        let first = parser.settle_quiet();
        assert_eq!(first.loci.len(), 1);
        assert_eq!(first.loci[0].file.as_deref(), Some("job.py"));
        parser.feed(" C2065: 'x'\n");
        let second = parser.settle_quiet();
        assert_eq!(second.loci.len(), 1);
        assert_eq!(second.loci[0].file.as_deref(), Some("main.cpp"));
        assert!(parser.finish().loci.is_empty());
    }

    #[test]
    fn msvc_locations_follow_parentheses_in_the_path() {
        let source = r"C:\dev\App (2)\main.cpp";
        let header = r"C:\Program Files (x86)\Windows Kits\sdk.h";
        let output = format!("{source}(42,9): error C2065: 'x'\n1>{header}(7) : warning C4005: 'min'\n");
        let loci = LocusParser::parse(RuleSet::builtin(), &output).loci;
        assert_eq!(loci.len(), 2);
        assert_eq!(loci[0].file.as_deref(), Some(source));
        assert_eq!(
            (loci[0].line, loci[0].col, loci[0].severity),
            (Some(42), Some(9), Severity::Error)
        );
        assert_eq!(loci[1].file.as_deref(), Some(header));
        assert_eq!(
            (loci[1].line, loci[1].col, loci[1].severity),
            (Some(7), None, Severity::Warning)
        );
    }

    #[test]
    fn a_message_open_at_the_piece_limit_keeps_its_first_line() {
        let rules = RuleSet::builtin();
        let cmake = rules.find("cmake").unwrap();
        let header = |file: &str| format!("CMake Error at {file}:7 (call\n");
        let filler = "  argument argument argument\n";
        let first_len = MAX_PREFIX_BYTES - 512;
        // The region opens with a finished error, or with a `cmake-info` line that the second error's `)`
        // ends unmatched, still open at the limit.
        for (first, expected) in [
            (header("first.txt"), &["first.txt", "second.txt"][..]),
            ("  orphan.cmake:1 (call\n".to_owned(), &["second.txt"][..]),
        ] {
            let mut output = first;
            while output.len() < first_len {
                output.push_str(filler);
            }
            if expected.len() == 2 {
                output.push_str("end):\n");
            }
            output.push_str(&header("second.txt"));
            output.push_str(&filler.repeat(40));
            output.push_str("end):\n");
            output.push_str(&"[12/400] Building CXX object widget.cc\n".repeat(40));
            let files = |loci: Vec<Locus>| -> Vec<String> {
                loci.into_iter()
                    .filter(|l| l.rule == cmake)
                    .filter_map(|l| l.file.map(|f| f.to_string()))
                    .collect()
            };
            let whole = LocusParser::parse(Arc::clone(&rules), &output).loci;
            assert_eq!(files(whole), expected);
            let mut parser = LocusParser::new(Arc::clone(&rules));
            let cut = output.len() - 2048;
            let cut = output[..cut].rfind('\n').unwrap() + 1;
            let mut fed = parser.feed(&output[..cut]).loci;
            fed.extend(parser.feed(&output[cut..]).loci);
            fed.extend(parser.finish().loci);
            assert_eq!(files(fed), expected);
        }
    }

    fn spec(name: &str, regex: &str) -> RuleSpec {
        RuleSpec {
            name: name.into(),
            regex: regex.into(),
            origin: Origin::User,
            severity: None,
            link: None,
            column: ColumnSource::Group,
            unit: None,
            highlights: Vec::new(),
        }
    }

    #[test]
    fn an_unfinished_rule_cannot_hold_the_whole_build_log() {
        let rules = Arc::new(
            RuleSet::new([
                spec("location", r"^ERROR (?P<file>[^:]+):(?P<line>\d+)"),
                spec("fallback", r"^ERROR x$"),
            ])
            .unwrap(),
        );
        let mut parser = LocusParser::new(Arc::clone(&rules));
        let first = "ERROR x\n";
        let progress = "[12/400] Building CXX object widget.cc\n".repeat(512);
        let chunks = 2 * MAX_PREFIX_BYTES / progress.len();
        let mut hits = parser.feed(first).loci;
        for _ in 0..chunks {
            hits.extend(parser.feed(&progress).loci);
            assert!(parser.text.len() <= MAX_PREFIX_BYTES);
        }
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].rule, rules.find("fallback").unwrap());
        let mut later = parser.feed("ERROR main.cc:42\n").loci;
        later.extend(parser.finish().loci);
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].file.as_deref(), Some("main.cc"));
        assert_eq!(later[0].line, Some(42));

        // A single large feed must also stop extending the piece that contains the prefix.
        let log = format!("{first}{}", progress.repeat(chunks));
        let regions = parser.candidates(&log);
        assert!(regions[1][0].end < log.len());
    }

    #[test]
    fn a_reference_inherits_the_directory_even_after_the_filename_settles() {
        let mut parser = LocusParser::new(RuleSet::builtin());
        let diagnostic = "error: missing\n --> src/main.rs:2:18\n";
        parser.report_directory(diagnostic.find("src/").unwrap(), "/work".into());
        parser.report_directory(diagnostic.len(), "/next".into());
        let settled = parser.feed(&format!("{diagnostic}{}", "\n".repeat(100)));
        assert_eq!(settled.loci.len(), 1);
        assert_eq!(parser.reported.len(), 1);
        parser.feed("2 | let x = y;\n");
        let reference = parser.finish().loci.pop().unwrap();
        assert_eq!(reference.file.as_deref(), Some("src/main.rs"));
        assert_eq!(reference.reported_dir.as_deref(), Some(Path::new("/work")));
    }

    #[test]
    fn a_gap_forgets_the_last_file_but_keeps_the_directory() {
        let mut parser = LocusParser::new(RuleSet::builtin());
        parser.feed("make: Entering directory '/work'\n::: a.rs:1:1\n");
        parser.skip_to(100);
        let mut loci = parser.feed("42 | source\n::: c.rs:3:1\n3 | source\n").loci;
        loci.extend(parser.finish().loci);
        assert_eq!(loci.len(), 3);
        assert_eq!(loci[0].file, None);
        assert_eq!(loci[2].file.as_deref(), Some("c.rs"));
        assert_eq!(loci[2].dir.as_deref(), Some("/work"));
    }

    #[test]
    fn a_line_that_never_ends_keeps_a_limited_number_of_directories() {
        let mut parser = LocusParser::new(RuleSet::builtin());
        for at in 0..MAX_REPORTS + 100 {
            parser.report_directory(at, format!("/d{at}").into());
        }
        assert_eq!(parser.reported.len(), MAX_REPORTS);
        let kept = |report: Option<&(usize, Arc<Path>)>| report.map(|(at, _)| *at);
        assert_eq!(kept(parser.reported.front()), Some(0), "where the line starts");
        assert_eq!(kept(parser.reported.back()), Some(MAX_REPORTS + 99), "the newest");
    }

    #[test]
    fn a_match_across_the_frontier_keeps_the_window_on_a_line_start() {
        let rules = Arc::new(
            RuleSet::new([
                spec("a", r"^(?P<file>x)"),
                spec("b", r"(?P<file>x)\n(?P<line>[0-9]+)"),
            ])
            .unwrap(),
        );
        let out = "ax\n7\nl1\nl2\nl3\n";
        let whole = LocusParser::parse(Arc::clone(&rules), out).loci;
        assert_eq!(whole.len(), 1);
        assert_eq!((whole[0].span.clone(), whole[0].line), (1..4, Some(7)));
        for size in [1, 2, 3, 4, 7] {
            let mut parser = LocusParser::new(Arc::clone(&rules));
            let mut loci = Vec::new();
            for chunk in out.as_bytes().chunks(size) {
                loci.extend(parser.feed(std::str::from_utf8(chunk).unwrap()).loci);
            }
            loci.extend(parser.finish().loci);
            assert_eq!(loci, whole, "chunks of {size}");
        }
    }

    #[test]
    fn dense_output_parses_the_same_in_any_batch() {
        let mut out = String::new();
        for i in 0..3_000 {
            out.push_str(&format!(
                "error[E0308]: mismatched types\n --> src/m{i}.rs:{}:9\n{} |     let x = 1;\n",
                i + 1,
                i + 1
            ));
        }
        let rules = RuleSet::builtin();
        let whole = LocusParser::parse(Arc::clone(&rules), &out).loci;
        assert_eq!(whole.len(), 6_000);
        for size in [4 << 10, 64 << 10] {
            let mut parser = LocusParser::new(Arc::clone(&rules));
            let mut loci = Vec::new();
            for chunk in out.as_bytes().chunks(size) {
                loci.extend(parser.feed(std::str::from_utf8(chunk).unwrap()).loci);
            }
            loci.extend(parser.finish().loci);
            assert_eq!(loci, whole, "batches of {size}");
        }
    }
}
