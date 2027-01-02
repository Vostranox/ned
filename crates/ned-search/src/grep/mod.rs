// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

pub mod options;
pub mod sink;
pub mod words;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, sinks};
use ignore::{DirEntry, ParallelVisitor, ParallelVisitorBuilder, WalkState};
use ned_base::{CancelToken, CpuBudget};
use ned_platform::fs::local::{file_id, path_id};
use ned_platform::fs::{FileId, Stat};
use ned_text::Text;

pub use options::{GrepOptions, USER_GLOBS};
pub use sink::{GrepBatch, GrepHit};
pub use words::GrepQuery;

use self::options::RG_IGNORE;
use self::words::Primary;
use crate::regex::RegexError;
use crate::walk::{WalkError, threads, walker};

const MAX_THREADS: usize = 8;

/// Hits from readable files are delivered even if the search returns `WalkError::Incomplete`.
/// Unless cancelled, the search continues after an engine error and returns the first one.
pub fn grep(
    roots: &[&Path],
    query: &GrepQuery,
    options: &GrepOptions,
    budget: Option<&CpuBudget>,
    cancel: &CancelToken,
    out: &(dyn Fn(GrepBatch) + Sync),
) -> Result<(), WalkError> {
    grep_with_unsaved(roots, query, options, &[], budget, cancel, out)
}

/// Unsaved text replaces file contents without changing which paths the walker visits.
pub fn grep_with_unsaved(
    roots: &[&Path],
    query: &GrepQuery,
    options: &GrepOptions,
    unsaved: &[(PathBuf, Text)],
    budget: Option<&CpuBudget>,
    cancel: &CancelToken,
    out: &(dyn Fn(GrepBatch) + Sync),
) -> Result<(), WalkError> {
    let unsaved = unsaved
        .iter()
        .take_while(|_| !cancel.is_cancelled())
        .filter_map(|(path, text)| Unsaved::of(path, text, None))
        .collect();
    grep_files(roots, query, options, unsaved, budget, cancel, Output::Plain(out))
}

/// Each batch comes from one file. Editable results need the identity of the open file or
/// the disk baseline of the unsaved text, even if something replaces the path before export.
pub fn grep_with_sources(
    roots: &[&Path],
    query: &GrepQuery,
    options: &GrepOptions,
    unsaved: &[(PathBuf, Text, Arc<Stat>)],
    budget: Option<&CpuBudget>,
    cancel: &CancelToken,
    out: &(dyn Fn(GrepBatch, &Arc<Stat>) + Sync),
) -> Result<(), WalkError> {
    let unsaved = unsaved
        .iter()
        .take_while(|_| !cancel.is_cancelled())
        .filter_map(|(path, text, stat)| Unsaved::of(path, text, Some(Arc::clone(stat))))
        .collect();
    grep_files(
        roots,
        query,
        options,
        unsaved,
        budget,
        cancel,
        Output::WithStat(out),
    )
}

#[derive(Clone, Copy)]
enum Output<'a> {
    Plain(&'a (dyn Fn(GrepBatch) + Sync)),
    WithStat(&'a (dyn Fn(GrepBatch, &Arc<Stat>) + Sync)),
}

fn grep_files(
    roots: &[&Path],
    query: &GrepQuery,
    options: &GrepOptions,
    unsaved: Vec<Unsaved>,
    budget: Option<&CpuBudget>,
    cancel: &CancelToken,
    out: Output<'_>,
) -> Result<(), WalkError> {
    cancel.check().map_err(|_| WalkError::Cancelled)?;
    let Some((first, rest)) = roots.split_first() else {
        return Ok(());
    };
    let globs: Vec<&str> = options.globs.iter().map(String::as_str).collect();
    let mut builder = walker(first, options.ignore, RG_IGNORE, &globs)?;
    for root in rest {
        builder.add(root);
    }
    if !options.types.is_empty() {
        builder.types(file_types(&options.types)?);
    }
    let threads = threads(budget, MAX_THREADS);
    let failed = OnceLock::new();
    let skipped = parking_lot::Mutex::new((0, String::new()));
    builder
        .threads(threads.count)
        .build_parallel()
        .visit(&mut Searchers {
            query,
            options,
            unsaved: &unsaved,
            cancel,
            out,
            failed: &failed,
            skipped: &skipped,
        });
    cancel.check().map_err(|_| WalkError::Cancelled)?;
    // An engine's error fails the whole search; a skipped file only leaves it incomplete.
    if let Some(e) = failed.into_inner() {
        return Err(WalkError::Regex(e));
    }
    let (count, first) = skipped.into_inner();
    if count != 0 {
        return Err(WalkError::Incomplete { count, first });
    }
    Ok(())
}

fn file_types(types: &[(String, bool)]) -> Result<ignore::types::Types, WalkError> {
    let mut builder = ignore::types::TypesBuilder::new();
    builder.add_defaults();
    for (name, negated) in types {
        if *negated {
            builder.negate(name);
        } else {
            builder.select(name);
        }
    }
    builder
        .build()
        .map_err(|err| WalkError::FileType(err.to_string()))
}

pub fn matches_text(query: &GrepQuery, text: &Text, cancel: &CancelToken) -> Result<bool, WalkError> {
    let options = GrepOptions {
        max_count: Some(1),
        max_columns: Some(0),
        ..GrepOptions::default()
    };
    let found = std::sync::atomic::AtomicBool::new(false);
    grep_text(Path::new(""), query, &options, text, cancel, &|_| {
        found.store(true, std::sync::atomic::Ordering::Relaxed);
    })?;
    Ok(found.into_inner())
}

pub fn grep_text(
    path: &Path,
    query: &GrepQuery,
    options: &GrepOptions,
    text: &Text,
    cancel: &CancelToken,
    out: &(dyn Fn(GrepBatch) + Sync),
) -> Result<(), WalkError> {
    let failed = OnceLock::new();
    let skipped = parking_lot::Mutex::default();
    let searchers = Searchers {
        query,
        options,
        unsaved: &[],
        cancel,
        out: Output::Plain(out),
        failed: &failed,
        skipped: &skipped,
    };
    searchers.searcher().search(path, Contents::Text(text, None));
    cancel.check().map_err(|_| WalkError::Cancelled)?;
    match failed.into_inner() {
        Some(e) => Err(WalkError::Regex(e)),
        None => Ok(()),
    }
}

struct Unsaved {
    /// The file's identity and real path. A hard link shares the identity, but it is a file of its own.
    id: Option<FileId>,
    real: PathBuf,
    text: Text,
    stat: Option<Arc<Stat>>,
}

impl Unsaved {
    fn of(path: &Path, text: &Text, stat: Option<Arc<Stat>>) -> Option<Unsaved> {
        Some(Unsaved {
            id: path_id(path).ok()?,
            real: std::fs::canonicalize(path).ok()?,
            text: text.clone(),
            stat,
        })
    }
}

enum Contents<'a> {
    File(std::fs::File),
    Text(&'a Text, Option<&'a Arc<Stat>>),
}

impl Contents<'_> {
    fn reader(&self) -> Box<dyn io::Read + '_> {
        match self {
            Contents::File(file) => Box::new(file),
            Contents::Text(text, _) => Box::new(TextReader {
                chunks: text.chunks(0..text.len()),
                left: b"",
            }),
        }
    }

    fn stat(&self) -> Arc<Stat> {
        match self {
            Contents::Text(_, stat) => stat.cloned().unwrap_or_default(),
            Contents::File(file) => {
                // A missing stamp must stay unverifiable. Looking up the path could bless a replacement.
                let Ok(meta) = file.metadata() else {
                    return Arc::default();
                };
                let mut stat = ned_platform::fs::local::stat_of(&meta);
                if stat.id.is_none() {
                    stat.id = file_id(file).ok().flatten().filter(|id| id.ino != 0);
                }
                Arc::new(stat)
            }
        }
    }
}

struct TextReader<'a> {
    chunks: ned_text::Chunks<'a>,
    left: &'a [u8],
}

impl io::Read for TextReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.left.is_empty() {
            let Some(chunk) = self.chunks.next() else {
                return Ok(0);
            };
            self.left = chunk.as_bytes();
        }
        io::Read::read(&mut self.left, buf)
    }
}

struct CancellableReader<'a, R> {
    reader: R,
    cancel: &'a CancelToken,
}

impl<R: io::Read> io::Read for CancellableReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Ok(0);
        }
        self.reader.read(buf)
    }
}

struct Searchers<'a> {
    query: &'a GrepQuery,
    options: &'a GrepOptions,
    unsaved: &'a [Unsaved],
    cancel: &'a CancelToken,
    out: Output<'a>,
    failed: &'a OnceLock<RegexError>,
    skipped: &'a parking_lot::Mutex<(usize, String)>,
}

impl<'a> Searchers<'a> {
    fn searcher(&self) -> FileSearcher<'a> {
        FileSearcher {
            query: self.query,
            options: self.options,
            unsaved: self.unsaved,
            cancel: self.cancel,
            out: self.out,
            failed: self.failed,
            skipped: self.skipped,
            searcher: SearcherBuilder::new()
                .line_number(true)
                .binary_detection(BinaryDetection::quit(b'\0'))
                .build(),
            batches: crate::walk::HitBatches::default(),
        }
    }
}

impl<'a> ParallelVisitorBuilder<'a> for Searchers<'a> {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 'a> {
        Box::new(self.searcher())
    }
}

struct FileSearcher<'a> {
    query: &'a GrepQuery,
    options: &'a GrepOptions,
    unsaved: &'a [Unsaved],
    cancel: &'a CancelToken,
    out: Output<'a>,
    failed: &'a OnceLock<RegexError>,
    skipped: &'a parking_lot::Mutex<(usize, String)>,
    searcher: Searcher,
    batches: crate::walk::HitBatches,
}

impl<'a> FileSearcher<'a> {
    fn skip(&self, reason: impl FnOnce() -> String) {
        let mut skipped = self.skipped.lock();
        if skipped.0 == 0 {
            skipped.1 = reason();
        }
        skipped.0 += 1;
    }

    fn search_path(&mut self, path: &Path) {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(err) => {
                self.skip(|| format!("{}: {err}", path.display()));
                return;
            }
        };
        let contents = match self.unsaved_of(path, &file) {
            Some(u) => Contents::Text(&u.text, u.stat.as_ref()),
            None => Contents::File(file),
        };
        self.search(path, contents);
    }

    fn unsaved_of(&self, path: &Path, file: &std::fs::File) -> Option<&'a Unsaved> {
        if self.unsaved.is_empty() {
            return None;
        }
        let id = file_id(file).ok()?;
        let mut same = self.unsaved.iter().filter(|u| u.id == id).peekable();
        same.peek()?;
        let real = std::fs::canonicalize(path).ok()?;
        same.find(|u| u.real == real)
    }

    fn search(&mut self, path: &Path, contents: Contents<'_>) {
        let query = self.query;
        match query.primary() {
            Primary::Rust(m) => self.search_with(m, path, &contents),
            #[cfg(feature = "pcre2")]
            Primary::Pcre2(m) => self.search_with(m, path, &contents),
        }
    }

    fn search_with<M: grep_matcher::Matcher>(&mut self, matcher: &M, path: &Path, contents: &Contents<'_>) {
        // Like `rg -m`, count only lines that pass verification for every word.
        let mut left = self.options.max_count;
        if left == Some(0) {
            return;
        }
        let mut shared = None;
        let (query, cancel, max, failed) = (self.query, self.cancel, self.options.max_columns, self.failed);
        let mut hits = Vec::new();
        let mut stat = None;
        let mut emit = |hits: &mut Vec<GrepHit>| {
            let batch = GrepBatch {
                hits: std::mem::take(hits),
            };
            match self.out {
                Output::Plain(out) => out(batch),
                Output::WithStat(out) => out(batch, stat.get_or_insert_with(|| contents.stat())),
            }
        };
        let searched = self.searcher.search_reader(
            matcher,
            CancellableReader {
                reader: contents.reader(),
                cancel,
            },
            sinks::Bytes(|line_number, line| {
                if cancel.is_cancelled() {
                    return Ok(false);
                }
                let line = line.strip_suffix(b"\n").unwrap_or(line);
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                match query.verify(line) {
                    Ok(true) => {
                        let omitted = max.is_some_and(|m| line.len() > m);
                        let omitted_match = if omitted && max != Some(0) {
                            query.first_span(line, cancel)
                        } else {
                            None
                        };
                        if cancel.is_cancelled() {
                            return Ok(false);
                        }
                        hits.push(GrepHit {
                            path: Arc::clone(shared.get_or_insert_with(|| {
                                Arc::from(ned_platform::path::into_shown(path.to_owned()))
                            })),
                            line_number,
                            line: if omitted { Vec::new() } else { line.to_vec() },
                            omitted,
                            omitted_match,
                        });
                        if self.batches.ready(hits.len()) {
                            emit(&mut hits);
                        }
                        if let Some(left) = &mut left {
                            *left -= 1;
                            if *left == 0 {
                                return Ok(false);
                            }
                        }
                    }
                    Ok(false) => {}
                    Err(e) => {
                        let _ = failed.set(e);
                    }
                }
                Ok(!cancel.is_cancelled())
            }),
        );
        if !hits.is_empty() {
            emit(&mut hits);
        }
        if let Err(e) = searched {
            if e.kind() == io::ErrorKind::Other {
                let _ = self.failed.set(RegexError::TooComplex(e.to_string()));
            } else {
                self.skip(|| format!("{}: {e}", path.display()));
            }
        }
    }
}

impl ParallelVisitor for FileSearcher<'_> {
    fn visit(&mut self, entry: Result<DirEntry, ignore::Error>) -> WalkState {
        if self.cancel.is_cancelled() {
            return WalkState::Quit;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                self.skip(|| err.to_string());
                return WalkState::Continue;
            }
        };
        if entry.file_type().is_some_and(|t| t.is_file()) {
            self.search_path(entry.path());
        }
        WalkState::Continue
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use parking_lot::Mutex;

    use super::*;

    #[test]
    fn all_batches_keep_the_open_file_even_if_its_path_is_replaced() {
        let scratch = ned_platform::test_tools::Scratch::new("grep-replaced").unwrap();
        let path = scratch.join("input.txt");
        let original = "hit\n".repeat(600);
        std::fs::write(&path, &original).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let id = file_id(&file).unwrap();
        std::fs::rename(&path, scratch.join("old.txt")).unwrap();
        std::fs::write(&path, "replacement\n").unwrap();

        let options = GrepOptions::default();
        let query = GrepQuery::new(&["hit"], &options).unwrap();
        let seen = Mutex::new(Vec::new());
        let out = |batch: GrepBatch, stat: &Arc<Stat>| {
            seen.lock().push((batch.hits.len(), Arc::clone(stat)));
        };
        let searchers = Searchers {
            query: &query,
            options: &options,
            unsaved: &[],
            cancel: &CancelToken::never(),
            out: Output::WithStat(&out),
            failed: &OnceLock::new(),
            skipped: &Mutex::default(),
        };
        searchers.searcher().search(&path, Contents::File(file));
        let seen = seen.into_inner();
        assert_eq!(seen.iter().map(|(count, _)| count).sum::<usize>(), 600);
        assert!(seen.len() > 1);
        let stat = &seen[0].1;
        assert_eq!(stat.id, id);
        assert_eq!(stat.len, original.len() as u64);
        assert!(seen.iter().all(|(_, other)| Arc::ptr_eq(stat, other)));
    }

    #[test]
    fn unsaved_hits_keep_the_buffers_disk_baseline() {
        let scratch = ned_platform::test_tools::Scratch::new("grep-buffer").unwrap();
        let path = scratch.join("input.txt");
        std::fs::write(&path, "base\n").unwrap();
        let baseline = Contents::File(std::fs::File::open(&path).unwrap()).stat();
        let unsaved = [(path.clone(), Text::from("hit\n"), Arc::clone(&baseline))];
        std::fs::write(&path, "changed on disk\n").unwrap();

        let options = GrepOptions::default();
        let query = GrepQuery::new(&["hit"], &options).unwrap();
        let seen = Mutex::new(Vec::new());
        grep_with_sources(
            &[&path],
            &query,
            &options,
            &unsaved,
            None,
            &CancelToken::never(),
            &|batch, stat| {
                assert!(Arc::ptr_eq(stat, &baseline));
                seen.lock().extend(batch.hits);
            },
        )
        .unwrap();
        let hits = seen.into_inner();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, b"hit");
    }

    #[test]
    fn omitted_lines_do_not_retry_empty_matches_or_need_columns_for_existence() {
        let line = format!("{}needle", "a".repeat(64 * 1024));
        let text = Text::from(line.as_str());
        let mut options = GrepOptions::default();
        let query = GrepQuery::new(&[".*z|", "needle"], &options).unwrap();
        let cancel = CancelToken::detached();
        let needle = line.len() - 6..line.len();
        for (max, expected) in [(1000, Some(needle)), (0, None)] {
            options.max_columns = Some(max);
            let hits = Mutex::new(Vec::new());
            grep_text(Path::new("log"), &query, &options, &text, &cancel, &|batch| {
                hits.lock().extend(batch.hits)
            })
            .unwrap();
            let hits = hits.into_inner();
            assert_eq!(hits.len(), 1);
            assert!(hits[0].omitted);
            assert_eq!(hits[0].omitted_match, expected);
        }
        cancel.cancel();
        assert_eq!(query.first_span(line.as_bytes(), &cancel), None);
    }

    #[test]
    fn stopping_a_file_with_no_matches_stops_at_the_next_read() {
        struct CancelOnMiss<'a>(&'a CancelToken);
        impl grep_matcher::Matcher for CancelOnMiss<'_> {
            type Captures = grep_matcher::NoCaptures;
            type Error = grep_matcher::NoError;

            fn find_at(&self, _: &[u8], _: usize) -> Result<Option<grep_matcher::Match>, Self::Error> {
                assert!(!self.0.is_cancelled(), "read again after cancellation");
                self.0.cancel();
                Ok(None)
            }

            fn new_captures(&self) -> Result<Self::Captures, Self::Error> {
                Ok(grep_matcher::NoCaptures::new())
            }
        }

        let scratch = ned_platform::test_tools::Scratch::new("grep-miss").unwrap();
        let path = scratch.join("miss.txt");
        let line = "miss\n";
        std::fs::write(&path, line.repeat(2)).unwrap();
        let options = GrepOptions::default();
        let query = GrepQuery::new(&["hit"], &options).unwrap();
        let cancel = CancelToken::detached();
        let mut worker = FileSearcher {
            query: &query,
            options: &options,
            unsaved: &[],
            cancel: &cancel,
            out: Output::Plain(&|_| panic!("no hits")),
            failed: &OnceLock::new(),
            skipped: &Mutex::default(),
            // The second line needs another read.
            searcher: SearcherBuilder::new().heap_limit(Some(line.len())).build(),
            batches: crate::walk::HitBatches::default(),
        };
        let file = Contents::File(std::fs::File::open(&path).unwrap());
        worker.search_with(&CancelOnMiss(&cancel), &path, &file);
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn missing_root_is_an_incomplete_search() {
        let opts = GrepOptions::default();
        let query = GrepQuery::new(&["ned-search"], &opts).expect("valid query");
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let missing = manifest.with_file_name("absent-grep-root");
        for roots in [
            vec![missing.as_path()],
            vec![manifest.as_path(), missing.as_path()],
        ] {
            let hits = Mutex::new(Vec::new());
            let err = grep(&roots, &query, &opts, None, &CancelToken::never(), &|batch| {
                hits.lock().extend(batch.hits)
            })
            .expect_err("missing coverage");
            assert!(
                matches!(err, WalkError::Incomplete {count: 1, first} if first.contains("absent-grep-root"))
            );
            assert_eq!(!hits.into_inner().is_empty(), roots.contains(&manifest.as_path()));
        }
    }

    #[test]
    fn unsaved_text_is_searched_in_place_of_its_file() {
        let scratch = ned_platform::test_tools::Scratch::new("grep-unsaved").unwrap();
        let file = |name: &str, text: &str| {
            let path = scratch.join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let gained = file("gained.txt", "plain\n");
        let lost = file("lost.txt", "hit\n");
        let hidden = file("hidden.txt", "plain\n");
        file(".ignore", "hidden.txt\n");
        file("saved.txt", "hit\n");
        let link = scratch.join("link.txt");
        std::fs::hard_link(&gained, &link).unwrap();
        let options = GrepOptions::default();
        let query = GrepQuery::new(&["hit"], &options).unwrap();
        let long = Text::from(format!("{}hit\n", "plain\n".repeat(20_000)).as_str());
        let unsaved = [
            (gained, long.clone()),
            (lost, Text::from("plain\n")),
            (hidden, Text::from("hit\n")),
            (scratch.join("gone.txt"), Text::from("hit\n")),
        ];
        let seen = Mutex::new(BTreeMap::new());
        let cancel = CancelToken::never();
        grep_with_unsaved(&[&scratch], &query, &options, &unsaved, None, &cancel, &|batch| {
            for hit in batch.hits {
                let name = hit.path.file_name().unwrap().to_string_lossy().into_owned();
                seen.lock().insert(name, hit.line_number);
            }
        })
        .unwrap();
        let want = [("gained.txt", 20_001), ("saved.txt", 1)].map(|(name, line)| (name.to_owned(), line));
        assert_eq!(seen.into_inner(), BTreeMap::from(want));
        assert_eq!(matches_text(&query, &long, &cancel), Ok(true));
        assert_eq!(matches_text(&query, &Text::from("plain"), &cancel), Ok(false));
    }

    #[test]
    fn a_line_ending_in_crlf_ends_before_the_cr() {
        let scratch = ned_platform::test_tools::Scratch::new("grep-crlf").unwrap();
        let path = scratch.join("dos.txt");
        std::fs::write(&path, "foo\r\nfoo bar\r\nfool\r\n").unwrap();
        let options = GrepOptions::default();
        let lines = |words: &[&str]| {
            let query = GrepQuery::new(words, &options).unwrap();
            let seen = Mutex::new(Vec::new());
            grep(
                &[&path],
                &query,
                &options,
                None,
                &CancelToken::never(),
                &|batch| {
                    seen.lock()
                        .extend(batch.hits.into_iter().map(|h| (h.line_number, h.line)));
                },
            )
            .unwrap();
            seen.into_inner()
        };
        assert_eq!(lines(&["foo$"]), [(1, b"foo".to_vec())]);
        assert_eq!(lines(&["(?<=f)oo$"]), [(1, b"foo".to_vec())], "with look-around");
        assert_eq!(
            lines(&["bar$", "foo"]),
            [(2, b"foo bar".to_vec())],
            "with two words"
        );
        // The CR stays a character that a blank or a typed CR matches, as in a buffer.
        for word in [r"foo\s", r"foo\r", r"(?<=f)oo\r"] {
            assert_eq!(lines(&[word]).first(), Some(&(1, b"foo".to_vec())), "{word}");
        }
    }

    #[cfg(feature = "pcre2")]
    #[test]
    fn host_search_keeps_the_cr_available_to_the_pattern() {
        let scratch = ned_platform::test_tools::Scratch::new("grep-host").unwrap();
        let path = scratch.join("dos.txt");
        let text = "foo\r\nbar\r\n$\r\nfoo\nbar\n$\nfoo x\r\n\r\n";
        std::fs::write(&path, text).unwrap();
        let options = GrepOptions::default();
        for (pattern, want) in [
            ("foo$", vec![1, 4]),
            ("^$", vec![8]),
            (r"[$]\s", vec![3]),
            (r"\$\s", vec![3]),
            (r"foo$|bar\s", vec![1, 2, 4]),
            (r"foo$\s", vec![1]),
            (r"foo$\b", vec![1, 4]),
            (r"(foo$|bar)\r", vec![1, 2]),
            ("(?<=f)oo$", vec![1, 4]),
            (r"(?<=f)oo$|bar\s", vec![1, 2, 4]),
            (r"(?<=f)oo$\s", vec![1]),
        ] {
            let seen = Mutex::new(Vec::new());
            let query = GrepQuery::new(&[pattern], &options).unwrap();
            grep(
                &[&path],
                &query,
                &options,
                None,
                &CancelToken::never(),
                &|batch| {
                    seen.lock().extend(batch.hits.into_iter().map(|h| h.line_number));
                },
            )
            .unwrap();
            assert_eq!(seen.into_inner(), want, "{pattern} here");
            let host = crate::regex::syntax::line_ends_before_cr(pattern);
            let rust = grep_regex::RegexMatcherBuilder::new()
                .multi_line(true)
                .line_terminator(Some(b'\n'))
                .build(&host);
            let mut found = Vec::new();
            let mut searcher = SearcherBuilder::new().line_number(true).build();
            let sink = sinks::Bytes(|n, _: &[u8]| {
                found.push(n);
                Ok(true)
            });
            match rust {
                Ok(m) => searcher.search_slice(&m, text.as_bytes(), sink),
                Err(_) => {
                    let m = grep_pcre2::RegexMatcherBuilder::new()
                        .multi_line(true)
                        .build(&host)
                        .unwrap();
                    searcher.search_slice(&m, text.as_bytes(), sink)
                }
            }
            .unwrap();
            assert_eq!(found, want, "{pattern} as {host}");
        }
    }

    #[test]
    fn max_count_keeps_the_first_matching_lines_of_each_file() {
        let root = std::env::temp_dir().join(format!("ned-grep-max-count-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "foo bar\nfoo\nbar foo\nfoo bar\n").unwrap();
        std::fs::write(root.join("b.txt"), "foo bar\n").unwrap();
        let lines = |max_count| {
            let options = GrepOptions {
                max_count,
                ..GrepOptions::default()
            };
            let query = GrepQuery::new(&["foo", "bar"], &options).unwrap();
            let found = Mutex::new(BTreeMap::<String, Vec<u64>>::new());
            let out = |batch: GrepBatch| {
                let mut found = found.lock();
                for hit in batch.hits {
                    let name = hit.path.file_name().unwrap().to_string_lossy().into_owned();
                    found.entry(name).or_default().push(hit.line_number);
                }
            };
            grep(
                &[root.as_path()],
                &query,
                &options,
                None,
                &CancelToken::never(),
                &out,
            )
            .unwrap();
            found.into_inner()
        };
        let all = lines(None);
        assert_eq!(all["a.txt"], [1, 3, 4]);
        let first = lines(Some(2));
        assert_eq!(first["a.txt"], [1, 3], "a line one word misses is no hit");
        assert_eq!(first["b.txt"], [1]);
        assert!(lines(Some(0)).is_empty(), "-m 0 reports none");
        let _ = std::fs::remove_dir_all(&root);
    }
}
