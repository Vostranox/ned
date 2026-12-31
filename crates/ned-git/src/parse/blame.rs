// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `git blame --incremental` prints commit headers only on first use. Each chunk
//! has its own optional `previous` and ends with `filename`.

use std::collections::HashMap;
use std::sync::Arc;

use memchr::memchr;
use ned_base::Merge;

use crate::error::GitError;
use crate::parse::quoted_path::{self, RepoPath};
use crate::parse::text;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameChunk {
    pub oid: String,
    /// The first line in the commit's version of the file (1-based).
    pub orig_line: u32,
    /// The first line in the blamed version (1-based).
    pub final_line: u32,
    pub lines: u32,
    pub filename: RepoPath,
    /// The parent commit and file name the lines came from, when the commit has a parent.
    pub previous: Option<(String, RepoPath)>,
    pub commit: Arc<BlameCommit>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlameCommit {
    pub author: String,
    /// The author's mail, with its angle brackets.
    pub author_mail: String,
    /// The author time, seconds since the epoch.
    pub author_time: i64,
    /// Signed UTC offset, e.g. `+0900`.
    pub author_tz: String,
    pub committer: String,
    pub committer_time: i64,
    pub summary: String,
    /// A root commit or the boundary of the requested range.
    pub boundary: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlameBatch(pub Vec<BlameChunk>);

impl Merge for BlameBatch {
    fn merge(&mut self, later: Self) {
        self.0.extend(later.0);
    }

    fn weight(&self) -> usize {
        self.0.len()
    }
}

#[derive(Debug, Default)]
pub struct BlameParser {
    pending: Vec<u8>,
    current: Option<Partial>,
    commits: HashMap<String, Arc<BlameCommit>>,
}

#[derive(Debug)]
struct Partial {
    oid: String,
    orig_line: u32,
    final_line: u32,
    lines: u32,
    previous: Option<(String, RepoPath)>,
    known: Option<Arc<BlameCommit>>,
    headers: Option<BlameCommit>,
}

impl BlameParser {
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<BlameChunk>, GitError> {
        let mut pending = std::mem::take(&mut self.pending);
        let scanned = pending.len();
        pending.extend_from_slice(chunk);
        let mut done = Vec::new();
        let mut start = 0;
        let mut result = Ok(());
        for nl in memchr::memchr_iter(b'\n', chunk).map(|i| scanned + i) {
            let line = &pending[start..nl];
            start = nl + 1;
            match self.line(line) {
                Ok(Some(chunk)) => done.push(chunk),
                Ok(None) => {}
                Err(err) => {
                    result = Err(err);
                    break;
                }
            }
        }
        pending.drain(..start);
        self.pending = pending;
        result.map(|()| done)
    }

    /// Checks that the output did not end inside a chunk.
    pub fn finish(self) -> Result<(), GitError> {
        if self.current.is_none() && self.pending.is_empty() {
            Ok(())
        } else {
            Err(bad("the output ends inside a chunk"))
        }
    }

    fn line(&mut self, line: &[u8]) -> Result<Option<BlameChunk>, GitError> {
        let Some(mut partial) = self.current.take() else {
            self.current = Some(self.chunk_start(line)?);
            return Ok(None);
        };
        let (key, value) = match memchr(b' ', line) {
            Some(space) => (&line[..space], &line[space + 1..]),
            None => (line, &b""[..]),
        };
        match key {
            b"filename" => return Ok(Some(self.finish_chunk(partial, path(value)))),
            b"previous" => {
                let space = memchr(b' ', value).ok_or_else(|| bad("previous"))?;
                partial.previous = Some((text(&value[..space]), path(&value[space + 1..])));
            }
            _ => {
                let known = partial.known.as_deref();
                let headers = partial
                    .headers
                    .get_or_insert_with(|| known.cloned().unwrap_or_default());
                header(headers, key, value)?;
            }
        }
        self.current = Some(partial);
        Ok(None)
    }

    fn chunk_start(&self, line: &[u8]) -> Result<Partial, GitError> {
        let line = std::str::from_utf8(line).map_err(|_| bad("a chunk header"))?;
        let mut words = line.split(' ');
        let oid = words
            .next()
            .filter(|o| o.len() >= 40)
            .ok_or_else(|| bad("a chunk header"))?;
        let mut number = || -> Result<u32, GitError> {
            words
                .next()
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| bad("a chunk header"))
        };
        let orig_line = number()?;
        let final_line = number()?;
        let lines = number()?;
        Ok(Partial {
            oid: oid.to_owned(),
            orig_line,
            final_line,
            lines,
            previous: None,
            known: self.commits.get(oid).cloned(),
            headers: None,
        })
    }

    fn finish_chunk(&mut self, partial: Partial, filename: RepoPath) -> BlameChunk {
        // If Git repeats headers, the new values override the cached ones.
        let commit = match (partial.headers, partial.known) {
            (None, Some(known)) => known,
            (headers, _) => {
                let commit = Arc::new(headers.unwrap_or_default());
                self.commits.insert(partial.oid.clone(), Arc::clone(&commit));
                commit
            }
        };
        BlameChunk {
            oid: partial.oid,
            orig_line: partial.orig_line,
            final_line: partial.final_line,
            lines: partial.lines,
            filename,
            previous: partial.previous,
            commit,
        }
    }
}

fn path(raw: &[u8]) -> RepoPath {
    RepoPath::from_bytes(&quoted_path::decode(raw))
}

fn header(commit: &mut BlameCommit, key: &[u8], value: &[u8]) -> Result<(), GitError> {
    let time = |what: &str| {
        std::str::from_utf8(value)
            .ok()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| bad(what))
    };
    match key {
        b"author" => commit.author = text(value),
        b"author-mail" => commit.author_mail = text(value),
        b"author-time" => commit.author_time = time("author-time")?,
        b"author-tz" => commit.author_tz = text(value),
        b"committer" => commit.committer = text(value),
        b"committer-time" => commit.committer_time = time("committer-time")?,
        b"summary" => commit.summary = text(value),
        b"boundary" => commit.boundary = true,
        // committer-mail, committer-tz and headers a later git adds.
        _ => {}
    }
    Ok(())
}

fn bad(what: &str) -> GitError {
    GitError::parse("blame", format!("--incremental: {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn sample() -> String {
        format!(
            "{A} 1 1 2\nauthor Ann\nauthor-mail <ann@x>\nauthor-time 100\nauthor-tz +0900\n\
             committer Ann\ncommitter-mail <ann@x>\ncommitter-time 100\ncommitter-tz +0900\n\
             summary First\nboundary\nfilename a.txt\n\
             {B} 3 3 1\nauthor Bob\nauthor-mail <bob@x>\nauthor-time 200\nauthor-tz +0000\n\
             committer Bob\ncommitter-mail <bob@x>\ncommitter-time 200\ncommitter-tz +0000\n\
             summary Second\nprevious {A} a.txt\nfilename a.txt\n\
             {A} 4 4 1\nfilename a.txt\n"
        )
    }

    #[test]
    fn previous_and_filename_belong_to_their_chunk_and_are_unquoted() {
        let out = format!(
            "{B} 1 1 1\nauthor Bob\nsummary Second\nprevious {A} \"old\\tname\"\nfilename b.txt\n\
             {B} 5 5 1\nfilename \"a\\\"b.txt\"\n"
        );
        let mut parser = BlameParser::default();
        let chunks = parser.push(out.as_bytes()).unwrap();
        parser.finish().unwrap();
        assert_eq!(
            chunks[0].previous,
            Some((A.to_owned(), RepoPath::from("old\tname")))
        );
        assert_eq!(
            chunks[1].previous, None,
            "a chunk without its own previous line has none"
        );
        assert_eq!(chunks[1].filename, RepoPath::from("a\"b.txt"));
        assert!(Arc::ptr_eq(&chunks[0].commit, &chunks[1].commit));
    }

    #[test]
    fn a_stream_parses_across_chunks_and_errors_are_reported() {
        let sample = sample();
        let mut parser = BlameParser::default();
        let mut chunks = Vec::new();
        for piece in sample.as_bytes().chunks(7) {
            chunks.extend(parser.push(piece).unwrap());
        }
        parser.finish().unwrap();
        assert_eq!(chunks.len(), 3);
        let mut broken = BlameParser::default();
        assert!(broken.push(b"nonsense\n").is_err());
        let mut open = BlameParser::default();
        open.push(format!("{A} 1 1 1\nauthor A\n").as_bytes()).unwrap();
        assert!(open.finish().is_err());
    }
}
