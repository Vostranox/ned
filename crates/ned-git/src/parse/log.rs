// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `git log -z` and `stash list -z` use fixed counts of NUL-terminated fields.
//! With `-L`, the patch runs up to the next commit ID or EOF, without a trailing NUL.
//! With `--graph`, the first row precedes the ID and later rows follow the subject.

use std::str;

use memchr::{memchr, memrchr};
use ned_base::Merge;
use tokio_util::bytes::Bytes;

use crate::error::GitError;
use crate::parse::quoted_path::RepoPath;
use crate::parse::text;

/// `-z` supplies the final NUL. Each `%x00` separates two fields.
pub const FORMAT: &str = "--format=%H%x00%h%x00%P%x00%D%x00%aN%x00%aE%x00%at%x00%s";

/// The fields of [`FORMAT`].
const FIELDS: usize = 8;

pub const STASH_FORMAT: &str = "--format=%gd%x00%H%x00%aN%x00%at%x00%gs";

/// The fields of [`STASH_FORMAT`].
const STASH_FIELDS: usize = 5;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogEntry {
    pub oid: String,
    pub short: String,
    pub parents: Vec<String>,
    /// Its decorations as `%D` prints them (`HEAD -> refs/heads/main`, `tag: refs/tags/v1.0`).
    pub refs: Vec<String>,
    pub author: String,
    pub email: String,
    /// The author time, seconds since the epoch.
    pub time: i64,
    pub subject: String,
    /// The path at this commit in a log that follows renames.
    pub file: Option<RepoPath>,
    /// The patch git wrote after the commit (`-L`): a diff's text, else empty.
    pub patch: Bytes,
    pub graph: GraphRow,
    /// The graph's rows between the commit and the next one.
    pub graph_after: Vec<GraphRow>,
}

/// Lane colours use 0 for none, 1–8 for ANSI, 9–16 for bright or bold,
/// and 17–255 for indexed and true colours.
/// Git keeps a lane's colour across rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GraphRow {
    pub text: String,
    /// The colour of each byte of `text`.
    pub colors: Vec<u8>,
}

impl GraphRow {
    fn parse(raw: &[u8]) -> GraphRow {
        let mut row = GraphRow::default();
        let mut color = 0;
        let mut rest = raw;
        while let Some((&b, tail)) = rest.split_first() {
            if b == 0x1b {
                let end = tail.iter().position(|&c| c == b'm').map_or(tail.len(), |i| i + 1);
                let params = tail.get(1..end.saturating_sub(1)).unwrap_or_default();
                color = sgr_color(params, color);
                rest = &tail[end..];
                continue;
            }
            row.text.push(char::from(b));
            row.colors.push(color);
            rest = tail;
        }
        row
    }
}

fn sgr_color(params: &[u8], color: u8) -> u8 {
    let numbers: Vec<u32> = str::from_utf8(params)
        .unwrap_or_default()
        .split(';')
        .map(|n| n.parse().unwrap_or(0))
        .collect();
    let bold = numbers.contains(&1);
    match numbers.as_slice() {
        [] | [0] => 0,
        [.., 38, 5, n] => 17 + (n % 239) as u8,
        [.., 38, 2, r, g, b] => 17 + ((r ^ g ^ b) % 239) as u8,
        [.., code @ 30..=37] => (code - 29) as u8 + if bold { 8 } else { 0 },
        [.., code @ 90..=97] => (code - 81) as u8,
        _ => color,
    }
}

fn is_graph(b: u8) -> bool {
    matches!(b, b'*' | b'|' | b'/' | b'\\' | b'_' | b'-' | b'.' | b' ')
}

fn split_graph(field: &[u8]) -> (&[u8], &[u8]) {
    let mut at = 0;
    while let Some(&b) = field.get(at) {
        if b == 0x1b {
            at += field[at..]
                .iter()
                .position(|&c| c == b'm')
                .map_or(field.len() - at, |i| i + 1);
        } else if is_graph(b) {
            at += 1;
        } else {
            break;
        }
    }
    field.split_at(at)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StashEntry {
    pub selector: String,
    /// The stash commit, stable when older entries are renumbered.
    pub oid: String,
    pub author: String,
    /// Seconds since the epoch.
    pub time: i64,
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogBatch(pub Vec<LogEntry>);

impl Merge for LogBatch {
    fn merge(&mut self, later: Self) {
        self.0.extend(later.0);
    }

    fn weight(&self) -> usize {
        self.0.len()
    }
}

pub fn parse(out: &[u8]) -> Result<Vec<LogEntry>, GitError> {
    LogParser::default().parse(out)
}

/// The object id in the successful output of `git stash drop` (run with C messages).
pub fn dropped_oid(stdout: &[u8]) -> Option<&str> {
    let (_, oid) = str::from_utf8(stdout)
        .ok()?
        .trim_end()
        .strip_suffix(')')?
        .rsplit_once(" (")?;
    (matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())).then_some(oid)
}

pub fn parse_stashes(out: &[u8]) -> Result<Vec<StashEntry>, GitError> {
    let mut fields = Fields::new(out);
    let mut stashes = Vec::new();
    while let Some(record) = fields.record::<STASH_FIELDS>() {
        let [selector, oid, author, time, message] = record;
        stashes.push(StashEntry {
            selector: text(selector),
            oid: text(oid),
            author: text(author),
            time: number(time).ok_or_else(|| bad("stash list", "a stash time"))?,
            message: text(message),
        });
    }
    if fields.rest().iter().any(|b| !b.is_ascii_whitespace()) {
        return Err(bad("stash list", "the output ends inside a stash"));
    }
    Ok(stashes)
}

/// Hold the last commit until the next record or EOF reveals its patch.
#[derive(Debug, Default)]
pub struct LogParser {
    pending: Vec<u8>,
    held: Option<LogEntry>,
    fields: usize,
    follow: bool,
}

impl LogParser {
    pub(crate) fn new(follow: bool) -> Self {
        Self {
            follow,
            ..Self::default()
        }
    }

    pub(crate) fn parse(mut self, out: &[u8]) -> Result<Vec<LogEntry>, GitError> {
        let mut entries = self.push(out)?;
        entries.extend(self.finish()?);
        Ok(entries)
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<LogEntry>, GitError> {
        self.pending.extend_from_slice(chunk);
        // Rescanning a patch that spans many chunks would take quadratic time.
        self.fields += memchr::memchr_iter(0, chunk).count();
        if self.fields < FIELDS && !self.follow {
            return Ok(Vec::new());
        }
        let mut fields = Fields::new(&self.pending);
        let mut entries = Vec::new();
        while self.fields > 0 {
            if self.follow
                && let Some(commit) = &mut self.held
                && commit.file.is_none()
                && let Some(end) = memchr(0, fields.rest())
                && let Some((prefix, body)) = body_lines(&fields.rest()[..end])
                && let Some(name) = body.strip_prefix(prefix)
            {
                fields.rest = &fields.rest()[end + 1..];
                self.fields -= 1;
                commit.file = Some(RepoPath::from_bytes(name));
                continue;
            }
            if self.fields < FIELDS {
                break;
            }
            let record = fields
                .record::<FIELDS>()
                .ok_or_else(|| bad("log", "an incomplete record"))?;
            self.fields -= FIELDS;
            let (patch, oid) = split_patch(record[0]);
            let next = entry(oid, record)?;
            if let Some(mut done) = self.held.replace(next) {
                done.patch = unprefixed(patch);
                entries.push(done);
            }
        }
        let used = self.pending.len() - fields.rest().len();
        self.pending.drain(..used);
        Ok(entries)
    }

    pub fn finish(self) -> Result<Option<LogEntry>, GitError> {
        let rest = self.pending.as_slice();
        if rest.iter().all(u8::is_ascii_whitespace) {
            return Ok(self.held);
        }
        match self.held {
            Some(mut last) if self.fields == 0 => {
                last.patch = unprefixed(rest);
                if !last.patch.starts_with(b"diff --git ") || !super::diff::complete_line_patch(&last.patch) {
                    return Err(bad("log", "the output ends inside a commit"));
                }
                Ok(Some(last))
            }
            _ => Err(bad("log", "the output ends inside a commit")),
        }
    }
}

fn split_patch(field: &[u8]) -> (&[u8], &[u8]) {
    match memrchr(b'\n', field) {
        Some(at) => (&field[..at + 1], &field[at + 1..]),
        None => (&[], field),
    }
}

fn entry(oid: &[u8], record: [&[u8]; FIELDS]) -> Result<LogEntry, GitError> {
    let [_, short, parents, refs, author, email, time, subject] = record;
    // Only the line break is a separator here: a graph row may start with a space.
    let lead = oid.iter().take_while(|&&b| b == b'\n').count();
    let (graph, oid) = split_graph(&oid[lead..]);
    let mut rows = subject.split(|&b| b == b'\n');
    let subject = rows.next().unwrap_or_default();
    Ok(LogEntry {
        oid: text(oid),
        short: text(short),
        parents: words(parents),
        refs: decorations(refs),
        author: text(author),
        email: text(email),
        time: number(time).ok_or_else(|| bad("log", "an author time"))?,
        subject: text(subject),
        file: None,
        patch: Bytes::new(),
        graph: GraphRow::parse(graph),
        graph_after: rows.map(GraphRow::parse).collect(),
    })
}

/// Git repeats the blank separator line's graph before each patch line or followed
/// filename. Remove exactly those bytes, even when the filename starts with spaces.
fn body_lines(field: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = memchr(b'\n', field)?;
    let graph = &field[..at];
    split_graph(graph)
        .1
        .is_empty()
        .then_some((graph, &field[at + 1..]))
}

/// Older Git uses these prefixes even when it ignores the prefix options.
fn unprefixed(patch: &[u8]) -> Bytes {
    let (prefix, patch) = body_lines(patch).unwrap_or((&[], patch));
    let lines: Vec<&[u8]> = patch
        .split_inclusive(|&b| b == b'\n')
        .map(|line| line.strip_prefix(prefix).unwrap_or(line))
        .collect();
    let mut out = Vec::with_capacity(patch.len());
    let mut i = 0;
    while let Some(&line) = lines.get(i) {
        let Some((old_name, new_name, minus)) = prefixed_header(&lines[i..]) else {
            out.extend_from_slice(line);
            i += 1;
            continue;
        };
        let old = lines[i + minus];
        out.extend_from_slice(b"diff --git ");
        out.extend_from_slice(old_name);
        out.push(b' ');
        out.extend_from_slice(new_name);
        out.extend_from_slice(b"\n");
        for header in &lines[i + 1..i + minus] {
            out.extend_from_slice(header);
        }
        match old.strip_prefix(b"--- a/") {
            Some(name) => out.extend_from_slice(&[b"--- ", name].concat()),
            None => out.extend_from_slice(old),
        }
        out.extend_from_slice(b"+++ ");
        out.extend_from_slice(&lines[i + minus + 1][b"+++ b/".len()..]);
        i += minus + 2;
    }
    Bytes::from(out)
}

/// Mode and index lines can precede the paths. Git appends tabs to names with spaces.
fn prefixed_header<'a>(lines: &[&'a [u8]]) -> Option<(&'a [u8], &'a [u8], usize)> {
    let names = lines
        .first()?
        .strip_prefix(b"diff --git a/")?
        .strip_suffix(b"\n")?;
    let minus = 1 + lines[1..]
        .iter()
        .take_while(|line| !line.starts_with(b"diff --git ") && !line.starts_with(b"@@"))
        .position(|line| line.starts_with(b"--- "))?;
    let old = lines[minus].strip_suffix(b"\n")?;
    let new = lines
        .get(minus + 1)?
        .strip_prefix(b"+++ b/")?
        .strip_suffix(b"\n")?;
    let new_name = new.strip_suffix(b"\t").unwrap_or(new);
    let old_name = names.strip_suffix(new_name)?.strip_suffix(b" b/")?;
    let old = old.strip_suffix(b"\t").unwrap_or(old);
    (old == b"--- /dev/null" || old.strip_prefix(b"--- a/") == Some(old_name))
        .then_some((old_name, new_name, minus))
}

/// A record's first field may follow the newline git puts between `-z` records of some commands.
fn trim_separator(field: &[u8]) -> &[u8] {
    let start = field.iter().take_while(|b| b.is_ascii_whitespace()).count();
    &field[start..]
}

fn words(field: &[u8]) -> Vec<String> {
    field
        .split(|&b| b == b' ')
        .filter(|w| !w.is_empty())
        .map(text)
        .collect()
}

fn decorations(field: &[u8]) -> Vec<String> {
    let field = text(field);
    field
        .split(", ")
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .collect()
}

fn number(field: &[u8]) -> Option<i64> {
    str::from_utf8(trim_separator(field)).ok()?.trim().parse().ok()
}

fn bad(command: &str, what: &str) -> GitError {
    GitError::parse(command, what.to_owned())
}

struct Fields<'a> {
    rest: &'a [u8],
}

impl<'a> Fields<'a> {
    fn new(out: &'a [u8]) -> Self {
        Self { rest: out }
    }

    fn record<const N: usize>(&mut self) -> Option<[&'a [u8]; N]> {
        let mut record = [&b""[..]; N];
        let mut rest = self.rest;
        for field in &mut record {
            let end = memchr(0, rest)?;
            *field = &rest[..end];
            rest = &rest[end + 1..];
        }
        self.rest = rest;
        Some(record)
    }

    fn rest(&self) -> &'a [u8] {
        self.rest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(fields: &[&str]) -> Vec<u8> {
        fields.iter().flat_map(|f| f.bytes().chain([0])).collect()
    }

    #[test]
    fn a_followed_name_belongs_to_the_preceding_commit_even_across_chunks() {
        let mut out = record(&["b", "b", "a", "", "B", "b@x", "2", "rename"]);
        out.extend(b"\nnew.txt\0");
        out.extend(record(&["a", "a", "", "", "A", "a@x", "1", "create"]));
        out.extend(b"\n old\n\xff.txt\0");
        for size in [1, 7, out.len()] {
            let mut parser = LogParser::new(true);
            let mut entries = Vec::new();
            for chunk in out.chunks(size) {
                entries.extend(parser.push(chunk).unwrap());
            }
            entries.extend(parser.finish().unwrap());
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].file, Some(RepoPath::from("new.txt")));
            assert_eq!(entries[1].file, Some(RepoPath::from_bytes(b" old\n\xff.txt")));
        }
    }

    #[test]
    fn graph_lanes_are_not_part_of_followed_paths_or_line_patches() {
        let head = record(&["* a", "a", "", "", "A", "a@x", "1", "subject"]);
        let mut followed = head.clone();
        followed.extend(b"\x1b[31m|\x1b[m \n\x1b[31m|\x1b[m  file\nname\0");
        let rows = LogParser::new(true).parse(&followed).unwrap();
        assert_eq!(rows[0].file, Some(RepoPath::from(" file\nname")));

        let mut traced = head;
        traced.extend(b"  \n  diff --git a/x b/x\n  --- a/x\n  +++ b/x\n  @@ -1 +1 @@\n  -old\n  +new\n");
        let rows = parse(&traced).unwrap();
        assert!(rows[0].patch.starts_with(b"diff --git x x\n"));
        assert!(rows[0].patch.ends_with(b"-old\n+new\n"));
    }

    #[test]
    fn a_line_history_must_end_on_a_complete_patch() {
        let mut out = record(&["a", "a", "", "", "A", "a@x", "1", "s"]);
        let partial = [out.as_slice(), b"abcd"].concat();
        assert!(parse(&partial).is_err(), "partial next id");
        out.extend(b"\ndiff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n");
        for tail in ["", "+ne", "+new\nabcd", "+new\nabcd\n", "+new\n+extra\n"] {
            let mut parser = LogParser::default();
            parser.push(&out).unwrap();
            parser.push(tail.as_bytes()).unwrap();
            assert!(parser.finish().is_err(), "{tail:?}");
        }
        out.extend(b"+new\n");
        assert_eq!(parse(&out).unwrap().len(), 1);
    }

    #[test]
    fn a_line_log_keeps_each_commits_patch() {
        let patch = |text: &str| format!("\ndiff --git a.txt a.txt\n--- a.txt\n+++ a.txt\n{text}");
        let mut out = record(&["two", "t", "one", "", "A", "a@x", "2", "second"]);
        out.extend(patch("@@ -2,1 +2,1 @@\n-l2\n+L2\n").bytes());
        out.extend(record(&["one", "o", "", "", "A", "a@x", "1", "first"]));
        out.extend(patch("@@ -0,0 +2,1 @@\n+l2\n").bytes());
        for size in [1, 7, out.len()] {
            let mut parser = LogParser::default();
            let mut entries = Vec::new();
            for chunk in out.chunks(size) {
                entries.extend(parser.push(chunk).unwrap());
            }
            entries.extend(parser.finish().unwrap());
            assert_eq!(entries.len(), 2, "chunks of {size}");
            assert_eq!(entries[1].oid, "one", "the patch is no part of the next oid");
            assert!(
                entries[0].patch.ends_with(b"-l2\n+L2\n"),
                "{:?}",
                entries[0].patch
            );
            assert!(entries[0].patch.starts_with(b"diff --git"));
            assert!(entries[1].patch.ends_with(b"+l2\n"), "the last commit's patch");
        }
        assert!(
            parse(&record(&["a", "a", "", "", "A", "a@x", "1", "s"])).unwrap()[0]
                .patch
                .is_empty()
        );
    }

    #[test]
    fn a_graphed_log_keeps_each_rows_graph_and_colours() {
        let (red, green) = ("\x1b[31m", "\x1b[32m");
        let reset = "\x1b[m";
        let mut out = record(&[
            "*   aaaa",
            "a",
            "p q",
            "",
            "A",
            "a@x",
            "2",
            &format!("merge\n{red}|{reset}{green}\\{reset}  "),
        ]);
        out.extend(record(&[
            &format!("{red}|{reset} * bbbb"),
            "b",
            "q",
            "",
            "A",
            "a@x",
            "1",
            "side",
        ]));
        for size in [1, 5, out.len()] {
            let mut parser = LogParser::default();
            let mut entries = Vec::new();
            for chunk in out.chunks(size) {
                entries.extend(parser.push(chunk).unwrap());
            }
            entries.extend(parser.finish().unwrap());
            assert_eq!(entries.len(), 2, "chunks of {size}");
            assert_eq!(
                (entries[0].oid.as_str(), entries[1].oid.as_str()),
                ("aaaa", "bbbb")
            );
            assert_eq!(entries[0].graph.text, "*   ");
            assert_eq!(
                entries[0].graph.colors,
                [0, 0, 0, 0],
                "git leaves a commit's `*` plain"
            );
            assert_eq!(entries[0].subject, "merge");
            let after = &entries[0].graph_after;
            assert_eq!(after.len(), 1);
            assert_eq!(after[0].text, "|\\  ");
            assert_eq!(after[0].colors, [2, 3, 0, 0], "red is 2 and green 3, after none");
            assert_eq!(entries[1].graph.text, "| * ");
            assert_eq!(entries[1].graph.colors[0], 2);
            assert!(entries[1].graph_after.is_empty());
        }
        let plain = parse(&record(&["a", "a", "", "", "A", "a@x", "1", "s"])).unwrap();
        assert_eq!(plain[0].graph, GraphRow::default(), "no graph without `--graph`");
    }
}
