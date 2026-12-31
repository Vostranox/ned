// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! File finder. Prompts and visible projects share a watched walk per directory
//! and ignore mode. Keep discovery order once the user moves the selection.
//! Remote paths and unsupported flags use external fd.

mod walk;
mod warm;

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::iter::Peekable;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use memchr::memmem;
use ned_base::{CancelToken, Prio};
use ned_core::command::{ArgSpec, ArgValue, Args, CmdResult, Invocation, Prefix, look_up};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::option::opt;
use ned_core::project::root::normalize;
use ned_core::prompt::Asker;
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{CoreSender, TaskScope};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, Cx};
use ned_match::MatchSnapshot;
use ned_match::snapshot::IndexedPaths;
use ned_platform::fs::local::stat_of;
use ned_platform::fs::{Special, Stat};
use ned_search::regex::syntax::{hir_has_uppercase, required_literal};
use ned_search::regex::{CaseMode, Context, Matcher, Pattern, RegexError, Syntax};
use ned_search::walk::listing::KEEP;
use ned_search::walk::{
    EntryKind, Expire, IgnoreMode, KindFilter, Lease, Listing, ListingCache, Skipped, Timer, WalkError,
};
use smallvec::SmallVec;

use super::{
    CHUNK, Where, buffer_dir, command, common_dir, external, option_value, pick_in, project_root,
    region_seed, scope, search_label, searched_dirs, visit,
};
use crate::session::{
    self, Choice, PickerContext, PickerDef, SearchPlace, SearchReport, SessionSpec, SortOrder,
};
use crate::source::Source;
use crate::source::{Candidate, CandidateBatch, CandidateSink, Category, SourceRequest};
use crate::{input, lock};
use walk::{Directory, Walk};

pub const NAME: &str = "find";

pub(crate) const HISTORY: &str = "find";

/// Entries between cancellation checks.
const CANCEL_EVERY: usize = 4096;

const KEPT_RUNS: usize = 8;

/// Short words can match most paths. Cap path-only hits per root to bound
/// per-keystroke work. Refinement and export read the remaining paths.
const PATH_MATCHES: usize = 200;

/// Poll for cancellation while waiting on a shared walk.
const WAIT_STEP: Duration = Duration::from_millis(10);

/// Handled in-process in addition to `session::IGNORE_OFF`.
pub(crate) const MAPPED: &[&str] = &[
    "-I",
    "-t",
    "--type",
    "-e",
    "--extension",
    "-H",
    "--hidden",
    "-p",
    "--full-path",
    "-g",
    "--glob",
    "-d",
    "--max-depth",
    "-E",
    "--exclude",
    "-s",
    "--case-sensitive",
    "-i",
    "--ignore-case",
];

pub(crate) const VALUED: &[(&str, &str)] = &[
    ("-t", "--type"),
    ("-e", "--extension"),
    ("-d", "--max-depth"),
    ("-E", "--exclude"),
];

fn ignore_mode(options: &[Arc<str>]) -> IgnoreMode {
    if session::flag_words(options, VALUED)
        .any(|(word, flag)| flag && (word == "-I" || session::IGNORE_OFF.contains(&word)))
    {
        IgnoreMode::None
    } else {
        IgnoreMode::Standard
    }
}

struct Listings(Arc<ListingCache>);

#[derive(Default)]
struct SkippedNamed(bool);

pub(crate) fn notice_skipped(cx: &mut Cx<'_>, skipped: &Skipped) {
    if skipped.count == 0 || std::mem::replace(&mut cx.editor().ext.get_or_default::<SkippedNamed>().0, true)
    {
        return;
    }
    let first = skipped
        .first
        .as_deref()
        .map(|path| ned_platform::path::shown(path).into_owned());
    let message = match (skipped.count, first) {
        (1, Some(first)) => format!("File search skipped a folder it cannot read: {first}"),
        (n, Some(first)) => format!("File search skipped {n} folders it cannot read, the first: {first}"),
        (1, None) => "File search skipped a folder it cannot read".to_owned(),
        (n, None) => format!("File search skipped {n} folders it cannot read"),
    };
    cx.editor().message(message);
}

ned_core::declare_options! {
    /// How long, in milliseconds, to keep a file listing and its watches after the last finder
    /// closes and the last window showing a prepared project file goes away. Set this to 0 to release
    /// them immediately. A stale listing or one past `watch.max_watches` goes when its last user leaves.
    /// A new watch can require a timestamp check before reusing the listing.
    pub LISTING_KEEP_MS: u64 = "files.listing_keep_ms", default millis(KEEP), scopes GLOBAL, flags PERSIST,
        example 0, apply apply_listing_keep;
    /// Prepare the file finder for visible projects after a file visit settles. The listing and search
    /// index retain about 12.1 MiB per 100 000 files with 43-byte ASCII paths, plus the file watches.
    /// Longer paths and temporary walk batches use more. Turn this off to walk only when opening the finder.
    pub LISTING_PREWARM: bool = "files.listing_prewarm", default true, scopes GLOBAL, flags PERSIST,
        example false;
    /// Characters to type before listing matching files. Zero shows project files as soon as the picker opens.
    pub MIN_QUERY_CHARS: usize = "fd.min_query_chars", default 1, scopes GLOBAL | PROJECT, flags PERSIST,
        example 0;
    /// Options the fd picker takes before the typed ones (`-e rs`, `-t d`, `-u`).
    /// For `file.find_project` and `file.find_here`, as if typed first after ` -`: `-e rs` lists Rust files
    /// only by default, `-t d` directories, `-p` matches the words against the whole path, `-u` lists what
    /// the ignore files leave out. Built-in search includes hidden files, respects standard ignore
    /// files and requires every search term to match. It accepts `-t TYPE -e EXT -H -p -g -d N -E GLOB
    /// -s -i -I -u --no-ignore`. Other flags run `fd.program` with these defaults before the typed
    /// options. Project settings apply in that project's buffers. Changes affect new pickers.
    pub FLAGS: Vec<Arc<str>> = "fd.flags", default Vec::new(), scopes GLOBAL | PROJECT,
        example vec![Arc::from("-e"), Arc::from("rs")];
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn listing_keep(cx: &mut Cx<'_>) -> Duration {
    Duration::from_millis(session::option(cx.editor(), LISTING_KEEP_MS.name).unwrap_or(millis(KEEP)))
}

/// The new retention period applies from the next close.
fn apply_listing_keep(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let keep = args
        .first()
        .and_then(Value::as_int)
        .and_then(|ms| u64::try_from(ms).ok())
        .map_or(KEEP, Duration::from_millis);
    if let Some(listings) = cx.editor().ext.get::<Listings>() {
        listings.0.set_keep(keep);
    }
    Ok(Value::Nil)
}

pub(crate) fn listings(cx: &mut Cx<'_>) -> Arc<ListingCache> {
    if let Some(listings) = cx.editor().ext.get::<Listings>() {
        return Arc::clone(&listings.0);
    }
    let core = cx.services().core.clone();
    let timer: Timer = Arc::new(move |keep, expire| {
        core.apply("files.listing_keep", move |cx| expire_after(cx, keep, expire));
    });
    let mut cache = ListingCache::with_timer(cx.services().watch.clone(), timer);
    let core = cx.services().core.clone();
    cache.on_rescan(Arc::new(move |root, mode| {
        let root = root.to_owned();
        core.apply("files.listing_verify", move |cx| warm::verify(cx, root, mode));
    }));
    let cache = Arc::new(cache);
    cache.set_keep(listing_keep(cx));
    cx.editor().ext.insert(Listings(Arc::clone(&cache)));
    cache
}

fn expire_after(cx: &mut Cx<'_>, keep: Duration, expire: Expire) {
    let at = cx.services().clock.now() + keep;
    cx.spawn(TaskScope::Detached, "files.listing_keep", move |core| {
        Box::pin(async move {
            core.sleep_until(at).await;
            // If the editor is gone, so is its listing cache.
            let _ = core.update(|cx| {
                let entries = expire.run();
                session::trim_freed(cx, entries);
            });
        })
    });
}

/// `n` as an entry index or arena offset. The listing checks that both fit in 32 bits.
fn offset(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn build(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let Where { dir, .. } = scope(cx.editor(), ctx, NAME);
    let dirs = searched_dirs(cx.editor(), ctx, NAME, &dir);
    let label = search_label(cx.editor(), "Find file", &dirs);
    let flags = opt(cx.editor(), FLAGS, ctx.buffer, ctx.view);
    let syntax = input::regex_syntax(cx.editor());
    let fallback = external::Tool::fd(&dirs, &flags, syntax);
    let named = if dirs.len() > 1 {
        common_dir(&dirs)
    } else {
        dir.clone()
    };
    let source = FileSource {
        search: Arc::new(Search {
            core: cx.services().core.clone(),
            flags,
            syntax,
            runs: Mutex::new(Vec::new()),
        }),
        roots: shown_roots(&dirs),
        held: RefCell::default(),
        active: RefCell::default(),
    };
    if matches!(fallback.needed(&[]), Ok(false)) {
        let flags = session::split_flags(&source.search.flags, MAPPED, VALUED);
        source.start_walks(cx, ignore_mode(&flags));
    }
    let source = external::Fallback::new(Rc::new(source), fallback);
    Ok(SessionSpec {
        file_locations: true,
        dir: Some(named),
        // An export's header names the directories searched, not the one that holds them.
        place: (dirs.len() > 1).then_some(SearchPlace::Dirs(dirs)),
        // The completed listing already orders paths by depth, then by relative path.
        sort: SortOrder::Store,
        initial: region_seed(cx.editor(), ctx),
        min_query_chars: opt(cx.editor(), MIN_QUERY_CHARS, ctx.buffer, ctx.view),
        history: Some(Arc::from(HISTORY)),
        require_match: true,
        keymap: Some(Arc::from(super::prompt::SEARCH_MAP)),
        ..SessionSpec::new(label, Rc::new(source))
    })
}

/// A prompt owns every directory it searches until it closes. The active set follows the typed flags.
struct FileSource {
    search: Arc<Search>,
    roots: Vec<(PathBuf, String)>,
    held: RefCell<Vec<Rc<Directory>>>,
    active: RefCell<Vec<Rc<Directory>>>,
}

impl FileSource {
    fn start_walks(&self, cx: &mut Cx<'_>, mode: IgnoreMode) -> Vec<(Walk, String)> {
        let mut held = self.held.borrow_mut();
        let mut active = self.active.borrow_mut();
        active.clear();
        self.roots
            .iter()
            .map(|(root, shown)| {
                let dir = Directory::get(cx, root, mode);
                if !held.iter().any(|d| Rc::ptr_eq(d, &dir)) {
                    held.push(Rc::clone(&dir));
                }
                let walk = dir.start(cx, Prio::Io);
                active.push(dir);
                (walk, shown.clone())
            })
            .collect()
    }
}

impl Source for FileSource {
    fn name(&self) -> &str {
        NAME
    }
    fn category(&self) -> Category {
        Category::File
    }
    fn is_async(&self) -> bool {
        true
    }
    fn debounce(&self) -> Duration {
        Duration::ZERO
    }
    fn runs_on_options(&self, flags: &[Arc<str>]) -> bool {
        Flags::name_a_filter(flags)
    }
    fn listing_files(&self) -> Option<usize> {
        let active = self.active.borrow();
        let mut listing = false;
        let files = active
            .iter()
            .map(|dir| {
                let (count, running) = dir.progress();
                listing |= running;
                count
            })
            .sum();
        listing.then_some(files)
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let search = Arc::clone(&self.search);
        let given: Vec<_> = search.flags.iter().chain(req.options.iter()).cloned().collect();
        let options = session::split_flags(&given, MAPPED, VALUED).into_owned();
        let mode = ignore_mode(&options);
        let walks = self.start_walks(cx, mode);
        let held = self.active.borrow().clone();
        let job = cx
            .services()
            .cpu
            .run(Prio::Interactive, req.cancel.clone(), move |_| {
                search.run(&req, &sink, &options, walks);
                sink.close();
            });
        cx.spawn(TaskScope::Detached, "complete.fd", move |_| {
            Box::pin(async move {
                let _ = job.await;
                drop(held);
            })
        });
        Ok(())
    }
}

struct Arena {
    listing: Arc<Listing>,
    names: Folded,
    paths: Folded,
    /// Only single-line paths can be used verbatim as matcher rows.
    single_line: bool,
}

impl Arena {
    fn build(listing: Arc<Listing>) -> Arena {
        let paths = Folded::build((0..listing.len()).map(|i| listing.path(i)));
        Arena {
            names: Folded::build((0..listing.len()).map(|i| listing.name(i))),
            // Folded inserts one line feed per entry.
            single_line: memchr::memchr_iter(b'\n', &paths.folded).count() == listing.len(),
            paths,
            listing,
        }
    }
}

/// Always pass non-ASCII entries to the matcher. Unicode case folding can
/// match characters that ASCII folding misses.
struct Folded {
    folded: Vec<u8>,
    /// Entry boundaries come from offsets because paths can contain line feeds.
    ends: Vec<u32>,
    wide: Vec<u32>,
}

impl Folded {
    fn build<'a>(texts: impl ExactSizeIterator<Item = &'a str> + Clone) -> Folded {
        let bytes = texts.clone().map(str::len).sum::<usize>() + texts.len();
        let mut folded = Vec::with_capacity(bytes);
        let mut ends = Vec::with_capacity(texts.len());
        let mut wide = Vec::new();
        for (i, text) in texts.enumerate() {
            folded.push(b'\n');
            folded.extend(text.bytes().map(|b| b.to_ascii_lowercase()));
            ends.push(offset(folded.len()));
            if !text.is_ascii() {
                wide.push(offset(i));
            }
        }
        Folded { folded, ends, wide }
    }

    fn get(&self, i: usize) -> &[u8] {
        let start = if i == 0 { 1 } else { self.ends[i - 1] as usize + 1 };
        &self.folded[start..self.ends[i] as usize]
    }

    /// How many leading words the matcher can skip.
    /// `containing` passes non-ASCII entries through without proving a match.
    fn confirmed(&self, query: &Query) -> usize {
        usize::from(!query.exact && self.wide.is_empty() && matches!(query.words.as_slice(), [w] if w.plain))
    }

    fn containing<'a>(&'a self, literal: &'a [u8], from: u32) -> impl Iterator<Item = u32> + 'a {
        let finder = memmem::Finder::new(literal);
        let mut entry = from as usize;
        let mut at = entry
            .checked_sub(1)
            .map_or(0, |before| self.ends[before] as usize);
        let found = std::iter::from_fn(move || {
            while let Some(k) = finder.find(&self.folded[at..]) {
                let hit = at + k;
                while self.ends[entry] as usize <= hit {
                    entry += 1;
                }
                let start = entry
                    .checked_sub(1)
                    .map_or(1, |before| self.ends[before] as usize + 1);
                if hit >= start && hit + literal.len() <= self.ends[entry] as usize {
                    at = self.ends[entry] as usize;
                    return Some(offset(entry));
                }
                at = hit + 1;
            }
            None
        });
        let wide = self.wide[self.wide.partition_point(|&w| w < from)..]
            .iter()
            .copied();
        Merged {
            a: found.peekable(),
            b: wide.peekable(),
        }
    }
}

/// Merge sorted inputs, emitting shared values once.
struct Merged<A: Iterator<Item = u32>, B: Iterator<Item = u32>> {
    a: Peekable<A>,
    b: Peekable<B>,
}

impl<A: Iterator<Item = u32>, B: Iterator<Item = u32>> Iterator for Merged<A, B> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        match (self.a.peek(), self.b.peek()) {
            (Some(a), Some(b)) if a == b => {
                self.b.next();
                self.a.next()
            }
            (Some(a), Some(b)) if a < b => self.a.next(),
            (_, Some(_)) => self.b.next(),
            (Some(_), None) => self.a.next(),
            (None, None) => None,
        }
    }
}

/// The sorted union of the sorted, duplicate-free `a` and `b`.
fn union(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

struct Word {
    text: String,
    matcher: Matcher,
    /// Required lowercase ASCII literal for the name prefilter.
    literal: Option<Vec<u8>>,
    /// Unlike a name literal, this may contain `/`.
    path_literal: Option<Vec<u8>>,
    plain: bool,
}

impl Word {
    fn new(text: &str, case: CaseMode) -> Result<Word, RegexError> {
        let matcher = Pattern::compile(text, Syntax::Ned, case, Context::Names)?.matcher()?;
        let plain = text.is_ascii() && !text.contains(is_regex_syntax);
        let literal = if plain {
            Some(text.to_owned())
        } else {
            required_literal(text).map(|(literal, _)| literal)
        };
        let path_literal = literal
            .filter(|l| !l.is_empty() && l.is_ascii())
            .map(|l| l.to_ascii_lowercase().into_bytes());
        Ok(Word {
            text: text.to_owned(),
            matcher,
            literal: path_literal.clone().filter(|l| !l.contains(&b'/')),
            path_literal,
            plain,
        })
    }

    fn matches_path(&self, arena: &Arena, i: usize, exact: bool) -> Result<bool, RegexError> {
        let path = arena.listing.path(i);
        self.holds((path, arena.paths.get(i)), self.path_literal.as_deref(), exact)
    }

    fn holds(
        &self,
        (text, folded): (&str, &[u8]),
        literal: Option<&[u8]>,
        exact: bool,
    ) -> Result<bool, RegexError> {
        if !(self.plain && text.is_ascii()) {
            return self.matcher.is_match(text.as_bytes());
        }
        match (literal, exact) {
            (_, true) => Ok(text.contains(self.text.as_str())),
            (Some(literal), false) => Ok(memmem::find(folded, literal).is_some()),
            (None, false) => self.matcher.is_match(text.as_bytes()),
        }
    }

    fn first(
        &self,
        (text, folded): (&str, &[u8]),
        literal: Option<&[u8]>,
        exact: bool,
    ) -> Option<Range<usize>> {
        let regex = || self.matcher.find_at(text.as_bytes(), 0).ok().flatten();
        let found = match (literal, exact) {
            _ if !(self.plain && text.is_ascii()) => regex(),
            (_, true) => text.find(self.text.as_str()).map(|at| at..at + self.text.len()),
            (Some(literal), false) => memmem::find(folded, literal).map(|at| at..at + literal.len()),
            (None, false) => regex(),
        };
        found.filter(|range| !range.is_empty())
    }

    fn matches(&self, arena: &Arena, i: usize, exact: bool) -> Result<bool, RegexError> {
        let name = arena.listing.name(i);
        self.holds((name, arena.names.get(i)), self.literal.as_deref(), exact)
    }

    fn find(&self, arena: &Arena, i: usize, exact: bool) -> Option<Range<usize>> {
        let name = arena.listing.name(i);
        self.first((name, arena.names.get(i)), self.literal.as_deref(), exact)
    }

    fn find_path(&self, arena: &Arena, i: usize, exact: bool) -> Option<Range<usize>> {
        let path = arena.listing.path(i);
        self.first((path, arena.paths.get(i)), self.path_literal.as_deref(), exact)
    }
}

/// Outside a character class, with the `x` flag off.
fn is_regex_syntax(c: char) -> bool {
    matches!(
        c,
        '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
    )
}

struct Query {
    words: Vec<Word>,
    exact: bool,
    flags: Flags,
    path_matches: Option<usize>,
}

impl Query {
    fn new(words: &[String], flags: Flags, syntax: Syntax) -> Result<Query, RegexError> {
        let texts = words
            .iter()
            .map(|w| {
                if flags.glob {
                    Ok(glob_regex(w, flags.full_path))
                } else {
                    input::to_ned_regex(w, syntax)
                }
            })
            .collect::<Result<Vec<String>, _>>()?;
        // One uppercase letter makes all words exact, even in translated globs.
        let exact = match flags.case {
            Some(case) => case == CaseMode::Exact,
            None => texts.iter().any(|t| hir_has_uppercase(t)),
        };
        let case = if exact { CaseMode::Exact } else { CaseMode::Fold };
        let words = texts
            .iter()
            .map(|text| Word::new(text, case))
            .collect::<Result<_, _>>()?;
        Ok(Query {
            words,
            exact,
            flags,
            path_matches: Some(PATH_MATCHES),
        })
    }

    fn texts(&self) -> Vec<String> {
        self.words.iter().map(|w| w.text.clone()).collect()
    }

    /// Whether a matching directory hides its contents when directories are listed.
    fn prunes(&self) -> bool {
        self.flags.types.kinds.dirs
    }

    fn admits(&self, path: &str, name: &str, kind: EntryKind) -> bool {
        self.flags.types.kinds.accepts(kind)
            && self
                .flags
                .max_depth
                .is_none_or(|max| path.bytes().filter(|&b| b == b'/').count() < max)
            && !self.flags.excludes.iter().any(|e| e.leaves_out(path))
            && (self.flags.extensions.is_empty()
                || self.flags.extensions.iter().any(|ext| has_extension(name, ext)))
    }
}

/// fd requires a character before the dot, so `.rs` alone has no extension.
fn has_extension(name: &str, ext: &str) -> bool {
    let mut tail = name.chars().rev().flat_map(|c| c.to_lowercase().rev());
    ext.chars().rev().all(|e| tail.next() == Some(e)) && tail.next() == Some('.') && tail.next().is_some()
}

/// Both parts preserve listing order. With `-p`, all absolute path hits go in `names`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Hits {
    names: Vec<u32>,
    paths: Vec<u32>,
    /// `paths` holds all matches by relative path alone before this index.
    paths_to: u32,
    cut: bool,
}

impl Hits {
    fn len(&self) -> usize {
        self.names.len() + self.paths.len()
    }

    fn entry(&self, row: usize) -> usize {
        let i = if row < self.names.len() {
            self.names[row]
        } else {
            self.paths[row - self.names.len()]
        };
        i as usize
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Against {
    Name,
    Path,
    FullPath,
}

/// `within` supplies a previous run's hits and the first word to recheck.
/// Resume the path search where that run stopped if narrowing leaves room.
fn filter(
    arena: &Arena,
    query: &Query,
    within: Option<(&Hits, usize)>,
    cancel: &CancelToken,
) -> Result<Hits, WalkError> {
    let listing = &arena.listing;
    let mut filter = Filter {
        arena,
        query,
        fresh: within.is_none(),
        pruned: HashMap::new(),
        full: query.flags.full_path.then(|| FullPaths::new(listing.root())),
        cancel,
    };
    let end = offset(listing.len());
    // The literal index omits the root, which `-p` must also search.
    if query.flags.full_path {
        let names = match within {
            Some((earlier, first)) => {
                filter.pass(earlier.names.iter().copied(), first, Against::FullPath, None)?
            }
            None => filter.pass(0..end, 0, Against::FullPath, None)?,
        };
        return Ok(Hits {
            names,
            paths: Vec::new(),
            paths_to: end,
            cut: false,
        });
    }
    let (names, mut paths, from) = match within {
        Some((earlier, first)) => {
            let names = filter.pass(earlier.names.iter().copied(), first, Against::Name, None)?;
            let kept = filter.pass(earlier.paths.iter().copied(), first, Against::Path, None)?;
            // Lost name hits before `paths_to` need every word checked against the path.
            let judged = earlier
                .names
                .iter()
                .copied()
                .take_while(|&id| id < earlier.paths_to);
            let fell = filter.pass(skipping(judged, &names), 0, Against::Path, None)?;
            (names, union(&kept, &fell), earlier.paths_to)
        }
        None => {
            let names = match longest(query, |w| w.literal.as_deref()) {
                Some(literal) => {
                    let ids = arena.names.containing(literal, 0);
                    filter.pass(ids, arena.names.confirmed(query), Against::Name, None)?
                }
                None => filter.pass(0..end, 0, Against::Name, None)?,
            };
            (names, Vec::new(), 0)
        }
    };
    // One extra hit detects truncation.
    let limit = query.path_matches;
    // With no words, every eligible entry already matched by name.
    if limit.is_none_or(|n| paths.len() <= n) && from < end && !query.words.is_empty() {
        let left = limit.map(|n| n + 1 - paths.len());
        // The unsearched tail still needs the kind and metadata checks, even when narrowing.
        filter.fresh = true;
        let more = match longest(query, |w| w.path_literal.as_deref()) {
            Some(literal) => {
                let ids = skipping(arena.paths.containing(literal, from), &names);
                filter.pass(ids, arena.paths.confirmed(query), Against::Path, left)?
            }
            None => filter.pass(skipping(from..end, &names), 0, Against::Path, left)?,
        };
        paths.extend(more);
    }
    let cut = limit.filter(|&n| paths.len() > n);
    let paths_to = if let Some(limit) = cut {
        paths.truncate(limit);
        paths.last().map_or(0, |&id| id + 1)
    } else {
        end
    };
    Ok(Hits {
        names,
        paths,
        paths_to,
        cut: cut.is_some(),
    })
}

fn longest<'a>(query: &'a Query, literal: impl Fn(&'a Word) -> Option<&'a [u8]>) -> Option<&'a [u8]> {
    query.words.iter().filter_map(literal).max_by_key(|l| l.len())
}

/// The ascending `ids` that are not among the ascending `names`.
fn skipping<'a>(ids: impl Iterator<Item = u32> + 'a, names: &'a [u32]) -> impl Iterator<Item = u32> + 'a {
    let mut names = names.iter().copied().peekable();
    ids.filter(move |&id| {
        while names.next_if(|&name| name < id).is_some() {}
        names.peek() != Some(&id)
    })
}

struct Filter<'a> {
    arena: &'a Arena,
    query: &'a Query,
    /// Cached hits already passed the kind, depth, exclusion and extension checks.
    fresh: bool,
    pruned: HashMap<(&'a str, Against), bool>,
    full: Option<FullPaths>,
    cancel: &'a CancelToken,
}

impl<'a> Filter<'a> {
    /// Other walking threads may deliver children before their parent. The directory filter checks
    /// each distinct ancestor before publishing a descendant, even across batch boundaries.
    fn pruned(&mut self, path: &'a str, against: Against) -> Result<bool, RegexError> {
        let root = self.arena.listing.root();
        let q = self.query;
        for dir in ancestors(path) {
            let matched = match self.pruned.entry((dir, against)) {
                std::collections::hash_map::Entry::Occupied(hit) => *hit.get(),
                std::collections::hash_map::Entry::Vacant(slot) => {
                    let name = dir.rsplit('/').next().unwrap_or(dir);
                    let matched = q.admits(dir, name, EntryKind::Dir)
                        && match against {
                            Against::FullPath => {
                                all_match_text(&q.words, &ned_platform::path::shown(&root.join(dir)))?
                            }
                            Against::Name => all_match_text(&q.words, name)?,
                            Against::Path => {
                                all_match_text(&q.words, name)? || all_match_text(&q.words, dir)?
                            }
                        }
                        && (!q.flags.types.needs_stat()
                            || q.flags.types.hold(&root.join(dir), EntryKind::Dir));
                    *slot.insert(matched)
                }
            };
            if matched {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn pass(
        &mut self,
        ids: impl IntoIterator<Item = u32>,
        first: usize,
        against: Against,
        limit: Option<usize>,
    ) -> Result<Vec<u32>, WalkError> {
        let (arena, query) = (self.arena, self.query);
        let listing = &arena.listing;
        let words = &query.words[first..];
        let mut hits = Vec::new();
        for (k, id) in ids.into_iter().enumerate() {
            if limit.is_some_and(|limit| hits.len() >= limit) {
                break;
            }
            if k % CANCEL_EVERY == 0 {
                self.cancel.check().map_err(|_| WalkError::Cancelled)?;
            }
            let i = id as usize;
            if self.fresh && !query.admits(listing.path(i), listing.name(i), listing.kind(i)) {
                continue;
            }
            let matched = match (against, &mut self.full) {
                (Against::FullPath, Some(paths)) => all_match_text(words, paths.of(listing, i))?,
                _ => all_match(words, arena, i, query.exact, against)?,
            };
            if !matched {
                continue;
            }
            let types = query.flags.types;
            if self.fresh
                && types.needs_stat()
                && !types.hold(&listing.root().join(listing.path(i)), listing.kind(i))
            {
                continue;
            }
            if query.prunes() && self.pruned(listing.path(i), against)? {
                continue;
            }
            hits.push(id);
        }
        Ok(hits)
    }
}

fn all_match(
    words: &[Word],
    arena: &Arena,
    i: usize,
    exact: bool,
    against: Against,
) -> Result<bool, RegexError> {
    for word in words {
        let matched = match against {
            Against::Name => word.matches(arena, i, exact)?,
            Against::Path | Against::FullPath => word.matches_path(arena, i, exact)?,
        };
        if !matched {
            return Ok(false);
        }
    }
    Ok(true)
}

fn all_match_text(words: &[Word], text: &str) -> Result<bool, RegexError> {
    for word in words {
        if !word.matcher.is_match(text.as_bytes())? {
            return Ok(false);
        }
    }
    Ok(true)
}

struct FullPaths {
    buffer: String,
    start: usize,
}

impl FullPaths {
    fn new(root: &Path) -> FullPaths {
        let mut buffer = ned_platform::path::shown(root).into_owned();
        if !buffer.ends_with('/') {
            buffer.push('/');
        }
        FullPaths {
            start: buffer.len(),
            buffer,
        }
    }

    fn of(&mut self, listing: &Listing, i: usize) -> &str {
        self.buffer.truncate(self.start);
        self.buffer.push_str(listing.path(i));
        &self.buffer
    }
}

fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(i, _)| &path[..i])
}

struct Place {
    arena: Arc<Arena>,
    root: PathBuf,
    /// Prefix relative to the search roots' common directory.
    shown: String,
}

/// Keep indices in display order and materialize candidates only on demand.
pub(crate) struct FileMatches {
    index: Arc<FileIndex>,
    rows: Vec<OnceCell<Box<Candidate>>>,
}

/// The matcher and bulk readers share the index without retaining the display cache.
struct FileIndex {
    place: Place,
    query: Arc<Query>,
    hits: Arc<Hits>,
}

impl std::fmt::Debug for FileIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileIndex")
            .field("counts", &self.counts())
            .finish()
    }
}

impl IndexedPaths for FileIndex {
    fn counts(&self) -> (usize, usize) {
        (self.hits.names.len(), self.hits.paths.len())
    }

    fn path(&self, index: usize) -> &str {
        self.place.arena.listing.path(self.hits.entry(index))
    }
}

impl FileIndex {
    fn candidate(&self, k: usize) -> Candidate {
        let by_path = k >= self.hits.names.len();
        candidate(&self.place, &self.query, self.hits.entry(k), by_path)
    }
}

impl FileMatches {
    pub(crate) fn cut(&self) -> bool {
        self.index.hits.cut
    }

    pub(crate) fn index(&self) -> Arc<dyn IndexedPaths> {
        self.index.clone()
    }

    pub(crate) fn selection(&self, order: &Arc<MatchSnapshot>) -> FileSelection {
        FileSelection {
            index: Arc::clone(&self.index),
            order: Arc::clone(order),
        }
    }

    pub(crate) fn get(&self, id: u32) -> Option<&Candidate> {
        let k = id as usize;
        let row = self.rows.get(k)?;
        Some(row.get_or_init(|| Box::new(self.index.candidate(k))))
    }

    /// Follow a moved selection without scanning the whole result on the core. Each part of
    /// a completed listing is sorted by depth, then relative path.
    pub(crate) fn find(&self, text: &str) -> Option<u32> {
        let listing = &self.index.place.arena.listing;
        let depth = usize::from(crate::source::feed::depth(text).saturating_add(1));
        let find = |ids: &[u32]| {
            let at = ids.partition_point(|&i| {
                let i = i as usize;
                (listing.depth(i), listing.path(i)) < (depth, text)
            });
            (listing.path(*ids.get(at)? as usize) == text).then_some(at)
        };
        let names = &self.index.hits.names;
        find(names)
            .or_else(|| find(&self.index.hits.paths).map(|i| names.len() + i))
            .map(offset)
    }
}

pub struct FileSelection {
    index: Arc<FileIndex>,
    order: Arc<MatchSnapshot>,
}

impl FileSelection {
    fn collect<T>(
        &self,
        cancel: &CancelToken,
        item: impl Fn(usize) -> T,
    ) -> Result<Vec<T>, ned_base::Cancelled> {
        let mut rows = Vec::with_capacity(self.order.len());
        for row in self.order.rows(0..self.order.len()) {
            if rows.len().is_multiple_of(CHUNK) {
                cancel.check()?;
            }
            rows.push(item(row.id as usize));
        }
        Ok(rows)
    }

    /// Collect full paths on a worker even when the matcher clipped the display text.
    pub fn paths(
        &self,
        cancel: &CancelToken,
        path: impl Fn(&Path) -> PathBuf,
    ) -> Result<Vec<PathBuf>, ned_base::Cancelled> {
        self.collect(cancel, |k| path(&self.index.place.root.join(self.index.path(k))))
    }

    pub(crate) fn candidates(&self, cancel: &CancelToken) -> Result<Vec<Candidate>, CmdError> {
        Ok(self.collect(cancel, |k| self.index.candidate(k))?)
    }
}

struct Run {
    listing: Arc<Listing>,
    flags: Flags,
    words: Vec<String>,
    exact: bool,
    hits: Arc<Hits>,
}

fn shown_roots(dirs: &[PathBuf]) -> Vec<(PathBuf, String)> {
    let common = common_dir(dirs);
    dirs.iter()
        .map(|dir| {
            let shown = match dir.strip_prefix(&common) {
                Ok(rel) if dirs.len() > 1 && !rel.as_os_str().is_empty() => {
                    format!("{}/", ned_platform::path::shown(rel))
                }
                _ => String::new(),
            };
            (dir.clone(), shown)
        })
        .collect()
}

struct Search {
    core: CoreSender,
    flags: Vec<Arc<str>>,
    syntax: Syntax,
    runs: Mutex<Vec<Run>>,
}

impl Search {
    fn run(
        self: &Arc<Self>,
        req: &SourceRequest,
        sink: &CandidateSink,
        options: &[Arc<str>],
        walks: Vec<(Walk, String)>,
    ) {
        let typed: Vec<String> = input::words(&req.input).map(str::to_owned).collect();
        let flags = match Flags::parse(options) {
            Ok(flags) => flags,
            Err(err) => return self.report(req, err),
        };
        let mut query = match Query::new(&typed, flags, self.syntax) {
            Ok(query) => query,
            Err(err) => return self.report(req, err.to_string()),
        };
        if req.all_files {
            query.path_matches = None;
        }
        let query = Arc::new(query);
        let discovery_order =
            req.picker.is_some() && walks.iter().any(|(walk, _)| matches!(walk, Walk::Listing(_)));
        // Several roots add prefixes and directories add slashes. Keep regexp highlighting
        // and absolute-path matching on the worker, and stream walks still in discovery order.
        let indexed = req.pending_files.as_ref().filter(|_| {
            !discovery_order
                && walks.len() == 1
                && !query.flags.types.kinds.dirs
                && !query.flags.full_path
                && query.words.iter().all(|word| word.plain)
        });
        let mut streamed = false;
        let mut failed = false;
        let mut settled = Vec::new();
        // Preserve the order of repeated `--search-path` arguments, as fd does.
        for (walk, shown) in walks {
            let mut path_count = 0;
            let mut partial = false;
            let mut cut = false;
            let place = |arena: Arc<Arena>| Place {
                root: arena.listing.root().to_owned(),
                arena,
                shown: shown.clone(),
            };
            let loaded = walk.read(&req.cancel, |arena| {
                if req.picker.is_none() {
                    return Ok(());
                }
                let place = place(arena);
                let hits = filter(&place.arena, &query, None, &req.cancel)?;
                let paths = query
                    .path_matches
                    .map_or(hits.paths.len(), |limit| hits.paths.len().min(limit - path_count));
                if !cut && (hits.cut || paths < hits.paths.len()) {
                    session::report(&self.core, &req.cancel, SearchReport::Cut);
                    cut = true;
                }
                path_count += paths;
                partial = true;
                streamed |= !hits.names.is_empty() || paths != 0;
                send_hits(sink, &place, &query, &hits.names, &hits.paths[..paths], true)
            });
            let result = loaded.and_then(|arena| {
                let skipped = arena.listing.skipped();
                if skipped.count > 0 {
                    let skipped = skipped.clone();
                    self.core.apply("complete.fd", move |cx| {
                        notice_skipped(cx, &skipped);
                    });
                }
                let place = place(arena);
                if !partial {
                    let hits = self.hits(&place, &query, &req.cancel)?;
                    if let Some(indexed) = indexed
                        && place.arena.single_line
                    {
                        req.cancel.check().map_err(|_| WalkError::Cancelled)?;
                        *lock(indexed) = Some(FileMatches {
                            rows: vec![OnceCell::new(); hits.len()],
                            index: Arc::new(FileIndex {
                                place,
                                query: Arc::clone(&query),
                                hits,
                            }),
                        });
                        return Ok(());
                    }
                    if hits.cut {
                        session::report(&self.core, &req.cancel, SearchReport::Cut);
                    }
                    streamed |= discovery_order && !hits.paths.is_empty();
                    send_hits(sink, &place, &query, &hits.names, &hits.paths, discovery_order)?;
                }
                settled.push(place);
                Ok(())
            });
            match result {
                Err(WalkError::Cancelled) => return,
                Err(err) => {
                    failed = true;
                    self.report(req, err.to_string());
                }
                Ok(()) => {}
            }
        }
        if streamed && !failed {
            let search = Arc::clone(self);
            session::offer_order(
                &self.core,
                req.clone(),
                Arc::new(move |req, sink| {
                    for place in &settled {
                        let result = search.hits(place, &query, &req.cancel);
                        let Some(hits) = search.ordered_hits(req, result) else {
                            return;
                        };
                        if send_hits(sink, place, &query, &hits.names, &hits.paths, false).is_err() {
                            break;
                        }
                    }
                }),
            );
        }
    }

    /// The final order has its own request. Report a failed filter there so the
    /// session can keep the streamed rows instead of adopting a partial order.
    fn ordered_hits(&self, req: &SourceRequest, result: Result<Arc<Hits>, WalkError>) -> Option<Arc<Hits>> {
        match result {
            Ok(hits) => {
                if hits.cut {
                    session::report(&self.core, &req.cancel, SearchReport::Cut);
                }
                Some(hits)
            }
            Err(WalkError::Cancelled) => None,
            Err(err) => {
                self.report(req, err.to_string());
                None
            }
        }
    }

    fn hits(&self, place: &Place, query: &Query, cancel: &CancelToken) -> Result<Arc<Hits>, WalkError> {
        let hits: Arc<Hits> = match self.earlier(place, query) {
            Some(Earlier::Same(hits)) => hits,
            Some(Earlier::Within(hits, first)) => {
                filter(&place.arena, query, Some((&hits, first)), cancel)?.into()
            }
            None => filter(&place.arena, query, None, cancel)?.into(),
        };
        self.remember(place, query, &hits);
        Ok(hits)
    }

    fn earlier(&self, place: &Place, query: &Query) -> Option<Earlier> {
        let runs = lock(&self.runs);
        let words = query.texts();
        let comparable = runs.iter().filter(|run| {
            Arc::ptr_eq(&run.listing, &place.arena.listing)
                && run.flags == query.flags
                && query
                    .path_matches
                    .is_none_or(|limit| run.hits.paths.len() <= limit)
        });
        let mut best: Option<(&Run, usize)> = None;
        for run in comparable {
            if run.words == words && run.exact == query.exact {
                if run.hits.cut && query.path_matches.is_none() {
                    return Some(Earlier::Within(Arc::clone(&run.hits), words.len()));
                }
                return Some(Earlier::Same(Arc::clone(&run.hits)));
            }
            // Narrowing can reveal children hidden by a previously matching directory.
            if query.prunes() {
                continue;
            }
            if let Some(first) = narrows(&run.words, &words, run.exact != query.exact)
                && best.is_none_or(|(b, _)| run.hits.len() < b.hits.len())
            {
                best = Some((run, first));
            }
        }
        best.map(|(run, first)| Earlier::Within(Arc::clone(&run.hits), first))
    }

    fn remember(&self, place: &Place, query: &Query, hits: &Arc<Hits>) {
        let run = Run {
            listing: Arc::clone(&place.arena.listing),
            flags: query.flags.clone(),
            words: query.texts(),
            exact: query.exact,
            hits: Arc::clone(hits),
        };
        let mut runs = lock(&self.runs);
        runs.retain(|r| {
            !(Arc::ptr_eq(&r.listing, &run.listing) && r.flags == run.flags && r.words == run.words)
        });
        runs.insert(0, run);
        runs.truncate(KEPT_RUNS);
    }

    fn report(&self, req: &SourceRequest, message: String) {
        let message = format!("fd: {message}");
        let logged = message.clone();
        self.core
            .apply("complete.fd", move |cx| cx.editor().messages.push(logged));
        req.failed(&self.core, message);
    }
}

/// Streaming rows share one arrival-order bucket. The settled run also ranks name hits before path hits.
fn send_hits(
    sink: &CandidateSink,
    place: &Place,
    query: &Query,
    names: &[u32],
    paths: &[u32],
    streaming: bool,
) -> Result<(), WalkError> {
    let names = names.iter().map(|&i| (i, false));
    let paths = paths.iter().map(|&i| (i, true));
    let mut names = names.peekable();
    let mut paths = paths.peekable();
    let mut ids = std::iter::from_fn(|| {
        if streaming
            && paths
                .peek()
                .is_some_and(|p| names.peek().is_none_or(|n| p.0 < n.0))
        {
            paths.next()
        } else {
            names.next().or_else(|| paths.next())
        }
    })
    .peekable();
    while ids.peek().is_some() {
        let batch = ids
            .by_ref()
            .take(CHUNK)
            .map(|(i, by_path)| {
                let mut row = candidate(place, query, i as usize, by_path);
                if streaming {
                    row.by_path = false;
                }
                row
            })
            .collect();
        sink.push_blocking(CandidateBatch(batch))
            .map_err(|_| WalkError::Cancelled)?;
    }
    Ok(())
}

enum Earlier {
    Same(Arc<Hits>),
    /// Earlier hits and the first word to recheck.
    Within(Arc<Hits>, usize),
}

/// Return the first word to recheck only if no edit can widen the regexp.
/// A change in smart case invalidates every word.
fn narrows(old: &[String], new: &[String], case_changed: bool) -> Option<usize> {
    if old.is_empty() || new.len() < old.len() {
        return None;
    }
    let mut first = None;
    for (j, (was, now)) in old.iter().zip(new).enumerate() {
        if was == now {
            continue;
        }
        let typed = now.strip_prefix(was.as_str())?;
        if !typed.chars().all(narrows_word) {
            return None;
        }
        first.get_or_insert(j);
    }
    if case_changed {
        return Some(0);
    }
    Some(first.unwrap_or(old.len()))
}

fn narrows_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '~' | ',' | ':' | '@' | '=' | '%')
}

fn candidate(place: &Place, query: &Query, i: usize, by_path: bool) -> Candidate {
    let (listing, shown) = (&place.arena.listing, place.shown.as_str());
    let path = listing.path(i);
    let absolute = place.root.join(path);
    let highlights = if query.flags.full_path {
        let full = ned_platform::path::shown(&absolute);
        path_highlights(query, &full, full.len() - path.len(), shown.len())
    } else if by_path {
        matched_highlights(
            query,
            |word| word.find_path(&place.arena, i, query.exact),
            shown.len(),
        )
    } else {
        let name_at = shown.len() + path.len() - listing.name(i).len();
        matched_highlights(query, |word| word.find(&place.arena, i, query.exact), name_at)
    };
    let dir = listing.kind(i) == EntryKind::Dir;
    let text: Arc<str> = match (shown.is_empty(), dir) {
        (true, false) => Arc::from(path),
        (true, true) => Arc::from(format!("{path}/")),
        (false, false) => Arc::from(format!("{shown}{path}")),
        (false, true) => Arc::from(format!("{shown}{path}/")),
    };
    let target = if dir {
        Target::Dir(absolute)
    } else {
        Target::Location {
            file: FileRef::Path(absolute),
            at: LocPos::Byte(0),
            end: None,
        }
    };

    let candidate = Candidate::new(text)
        .with_target(target)
        .with_highlights(highlights);
    if by_path {
        candidate.matched_by_path()
    } else {
        candidate
    }
}

/// Map absolute matches past `from` to display offsets starting at `at`.
/// Matches entirely in the hidden root have no highlight.
fn path_highlights(query: &Query, full: &str, from: usize, at: usize) -> SmallVec<[Range<u32>; 2]> {
    let mut ranges: SmallVec<[Range<u32>; 2]> = query
        .words
        .iter()
        .filter_map(|word| word.matcher.find_at(full.as_bytes(), from).ok().flatten())
        .filter(|r| !r.is_empty())
        .filter_map(|r| {
            let shown = at + r.start - from..at + r.end - from;
            Some(u32::try_from(shown.start).ok()?..u32::try_from(shown.end).ok()?)
        })
        .collect();
    ranges.sort_unstable_by_key(|r| r.start);
    ranges
}

fn matched_highlights(
    query: &Query,
    find: impl Fn(&Word) -> Option<Range<usize>>,
    at: usize,
) -> SmallVec<[Range<u32>; 2]> {
    let mut ranges: SmallVec<[Range<u32>; 2]> = query
        .words
        .iter()
        .filter_map(find)
        .filter_map(|r| Some(u32::try_from(at + r.start).ok()?..u32::try_from(at + r.end).ok()?))
        .collect();
    ranges.sort_unstable_by_key(|r| r.start);
    ranges
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Flags {
    types: Types,
    extensions: Vec<String>,
    full_path: bool,
    glob: bool,
    /// Depth 1 means the root's immediate children.
    max_depth: Option<usize>,
    excludes: Vec<Exclude>,
    case: Option<CaseMode>,
}

/// An `-E` glob without an internal slash matches any component, otherwise it
/// matches the path and its ancestors.
#[derive(Clone, Debug)]
struct Exclude {
    text: String,
    matcher: Matcher,
    by_component: bool,
}

impl PartialEq for Exclude {
    fn eq(&self, other: &Exclude) -> bool {
        self.text == other.text
    }
}

impl Eq for Exclude {}

impl Exclude {
    fn new(glob: &str) -> Result<Exclude, String> {
        let pattern = Pattern::compile(
            &glob_regex(glob, true),
            Syntax::Ned,
            CaseMode::Exact,
            Context::Names,
        );
        let matcher = pattern
            .and_then(|p| p.matcher())
            .map_err(|err| format!("-E {glob}: {err}"))?;
        Ok(Exclude {
            text: glob.to_owned(),
            matcher,
            by_component: !glob.trim_matches('/').contains('/'),
        })
    }

    fn leaves_out(&self, path: &str) -> bool {
        let holds = |text: &str| self.matcher.is_match(text.as_bytes()).unwrap_or(false);
        if self.by_component {
            path.split('/').any(holds)
        } else {
            ancestors(path).any(holds) || holds(path)
        }
    }
}

/// Translate globset syntax to an anchored ned regexp.
fn glob_regex(glob: &str, literal_separator: bool) -> String {
    let (any, one) = if literal_separator {
        ("[^/]*", "[^/]")
    } else {
        (".*", ".")
    };
    let mut out = String::from("^");
    let mut chars = glob.chars().peekable();
    let mut braces = 0usize;
    while let Some(c) = chars.next() {
        match c {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                // `**/` also matches no directory at all.
                if chars.peek() == Some(&'/') {
                    chars.next();
                    out.push_str("(?:.*/)?");
                } else {
                    out.push_str(".*");
                }
            }
            '*' => out.push_str(any),
            '?' => out.push_str(one),
            '[' => {
                out.push('[');
                if chars.peek() == Some(&'!') {
                    chars.next();
                    out.push('^');
                }
                for c in chars.by_ref() {
                    if c == ']' {
                        break;
                    }
                    if c == '\\' || c == '[' {
                        out.push('\\');
                    }
                    out.push(c);
                }
                out.push(']');
            }
            '{' => {
                braces += 1;
                out.push_str("(?:");
            }
            '}' if braces > 0 => {
                braces -= 1;
                out.push(')');
            }
            ',' if braces > 0 => out.push('|'),
            '\\' => {
                if let Some(next) = chars.next() {
                    push_escaped(&mut out, next);
                }
            }
            c => push_escaped(&mut out, c),
        }
    }
    out.push('$');
    out
}

fn push_escaped(out: &mut String, c: char) {
    if is_regex_syntax(c) || matches!(c, '#' | '&' | '-' | '~') {
        out.push('\\');
    }
    out.push(c);
}

impl Flags {
    fn parse(options: &[Arc<str>]) -> Result<Flags, String> {
        let mut types: Option<Types> = None;
        let mut extensions = Vec::new();
        let (mut full_path, mut glob, mut case) = (false, false, None);
        let (mut max_depth, mut excludes) = (None, Vec::new());
        let mut words = options.iter().map(|o| &**o);
        while let Some(word) = words.next() {
            match word {
                "-p" | "--full-path" => full_path = true,
                "-g" | "--glob" => glob = true,
                "-s" | "--case-sensitive" => case = Some(CaseMode::Exact),
                "-i" | "--ignore-case" => case = Some(CaseMode::Fold),
                _ => {}
            }
            if let Some(value) = option_value(word, "-d", "--max-depth", &mut words) {
                let depth = value
                    .parse::<usize>()
                    .map_err(|_| format!("-d takes a number of levels, not {value}"))?;
                max_depth = Some(depth);
            } else if let Some(value) = option_value(word, "-E", "--exclude", &mut words) {
                excludes.push(Exclude::new(value)?);
            } else if let Some(value) = option_value(word, "-t", "--type", &mut words) {
                types.get_or_insert(Types::NONE).add(value)?;
            } else if let Some(value) = option_value(word, "-e", "--extension", &mut words) {
                let ext = value.trim_start_matches('.').to_lowercase();
                if !ext.is_empty() {
                    extensions.push(ext);
                }
            }
        }
        Ok(Flags {
            types: types.map_or(Types::FILES, Types::finish),
            extensions,
            full_path,
            glob,
            max_depth,
            excludes,
            case,
        })
    }

    /// A complete type or extension filter suffices without a pattern. A bare `-e` does not.
    fn name_a_filter(options: &[Arc<str>]) -> bool {
        let options = session::split_flags(options, MAPPED, VALUED);
        let mut words = options.iter().map(|o| &**o);
        while let Some(word) = words.next() {
            if option_value(word, "-d", "--max-depth", &mut words).is_some()
                || option_value(word, "-E", "--exclude", &mut words).is_some()
            {
                continue;
            }
            let value = option_value(word, "-t", "--type", &mut words)
                .or_else(|| option_value(word, "-e", "--extension", &mut words));
            if value.is_some_and(|v| !v.trim_start_matches('.').is_empty()) {
                return true;
            }
        }
        false
    }
}

/// `-t x` adds files and requires an execute bit. `-t e` adds both files and
/// directories if neither was selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Types {
    kinds: KindFilter,
    /// The special files listed, which [`EntryKind::Other`] does not tell apart.
    special: SpecialTypes,
    executable: bool,
    empty: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpecialTypes {
    sockets: bool,
    pipes: bool,
    block_devices: bool,
    char_devices: bool,
}

const TYPES: &str = "f d l x e s p b c";

impl Types {
    const NONE: Types = Types {
        kinds: KindFilter {
            files: false,
            dirs: false,
            symlinks: false,
            others: false,
        },
        special: SpecialTypes {
            sockets: false,
            pipes: false,
            block_devices: false,
            char_devices: false,
        },
        executable: false,
        empty: false,
    };

    const FILES: Types = Types {
        kinds: KindFilter::FILES,
        ..Types::NONE
    };

    fn add(&mut self, value: &str) -> Result<(), String> {
        match value {
            "f" | "file" => self.kinds.files = true,
            "d" | "dir" | "directory" => self.kinds.dirs = true,
            "l" | "symlink" => self.kinds.symlinks = true,
            "x" | "executable" => {
                self.kinds.files = true;
                self.executable = true;
            }
            "e" | "empty" => self.empty = true,
            "s" | "socket" => self.special.sockets = true,
            "p" | "pipe" => self.special.pipes = true,
            "b" | "block-device" => self.special.block_devices = true,
            "c" | "char-device" => self.special.char_devices = true,
            other => return Err(format!("unknown type -t {other} (supported: {TYPES})")),
        }
        self.kinds.others = self.special != Types::NONE.special;
        Ok(())
    }

    fn finish(mut self) -> Types {
        if self.empty && !self.kinds.files && !self.kinds.dirs {
            self.kinds.files = true;
            self.kinds.dirs = true;
        }
        self
    }

    fn needs_stat(self) -> bool {
        self.executable || self.empty || self.kinds.others
    }

    /// Check special types on the entry itself and execute bits on the link target.
    /// Defer metadata reads until after the cheap filters and word checks.
    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the CPU pool, in the filter of a run"
    )]
    fn hold(self, path: &Path, kind: EntryKind) -> bool {
        let lstat = || std::fs::symlink_metadata(path).map(|meta| stat_of(&meta));
        if kind == EntryKind::Other && !lstat().is_ok_and(|stat| self.special.accepts(stat.special)) {
            return false;
        }
        if self.executable && !std::fs::metadata(path).is_ok_and(|meta| is_executable(&stat_of(&meta))) {
            return false;
        }
        !self.empty
            || match kind {
                EntryKind::File => lstat().is_ok_and(|stat| stat.len == 0),
                EntryKind::Dir => std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none()),
                EntryKind::Symlink | EntryKind::Other => false,
            }
    }
}

impl SpecialTypes {
    fn accepts(self, special: Option<Special>) -> bool {
        match special {
            Some(Special::Socket) => self.sockets,
            Some(Special::Fifo) => self.pipes,
            Some(Special::Block { .. }) => self.block_devices,
            Some(Special::Char { .. }) => self.char_devices,
            None => false,
        }
    }
}

/// Platforms without mode bits have no matches for `-t x`.
fn is_executable(stat: &Stat) -> bool {
    stat.mode & 0o111 != 0
}

pub(crate) async fn visit_choice(core: &AsyncCx, inv: &Invocation, choice: Choice, dir: &Path) -> CmdResult {
    let Choice::Candidate(candidate) = choice else {
        return Ok(());
    };
    match &candidate.target {
        Some(target @ Target::Dir(_)) => visit::jump(core, inv, target).await,
        _ => visit::find_at(core, inv, &visit::path_of(&candidate, dir), candidate.location).await,
    }
}

pub(crate) async fn find_in(core: &AsyncCx, inv: &Invocation, asker: Asker, dir: PathBuf) -> CmdResult {
    let ((dir, named), asker) = if matches!(inv.prefix, Prefix::Universal(_)) {
        run_in(core, inv, asker, NAME).await?
    } else {
        ((dir.clone(), dir), asker)
    };
    let at = Where { dir, wide: false };
    let choice = pick_in(core, asker, NAME, at).await?;
    visit_choice(core, inv, choice, &named).await
}

/// The next picker build consumes the search directories. Return the first
/// and their common base for naming hits.
pub(crate) async fn run_in(
    core: &AsyncCx,
    inv: &Invocation,
    asker: Asker,
    name: &'static str,
) -> Result<((PathBuf, PathBuf), Asker), CmdError> {
    let answer = ask_dirs(core, inv, asker).await?;
    let check = async {
        let _activity = RunningActivity::begin(core, "search.dirs", "Checking the directories".to_owned())?;
        checked_dirs(core, answer).await
    };
    let (dirs, asker) = look_up(core, inv, check).await?;
    let first = dirs.first().cloned().unwrap_or_default();
    let named = common_dir(&dirs);
    if dirs.len() > 1 {
        core.update(|cx| super::search_several(cx.editor(), inv.view, name, dirs))?;
    }
    Ok(((first, named), asker))
}

/// Each comma-separated directory uses file prompt rules (`~/a//b` becomes `/b`).
pub(crate) async fn read_dirs(core: &AsyncCx, inv: &Invocation) -> Result<Vec<PathBuf>, CmdError> {
    let answer = ask_dirs(core, inv, Asker::of(inv)).await?;
    checked_dirs(core, answer).await
}

async fn ask_dirs(core: &AsyncCx, inv: &Invocation, asker: Asker) -> Result<Vec<PathBuf>, CmdError> {
    let spec = ArgSpec::File {
        prompt: Arc::from("Run in: "),
        must_exist: false,
        dir_only: true,
    };
    let from = buffer_dir(core, inv)?;
    let completed = core.update(|cx| session::several_files_next(cx.editor(), inv.view))?;
    let asked = ned_core::prompt::ask(core, asker, &spec, None).await;
    core.update(|cx| session::forget_several_files(cx.editor(), inv.view))?;
    let ArgValue::Text(answer) = asked? else {
        return Err(CmdError::user("No directory given"));
    };
    Ok(completed
        .parts(&answer)
        .filter(|(part, _)| !part.is_empty() || answer.is_empty())
        .map(|(part, selected)| selected.unwrap_or_else(|| ned_core::prompt::buffer::file_of(part, &from)))
        .collect())
}

async fn checked_dirs(core: &AsyncCx, answer: Vec<PathBuf>) -> Result<Vec<PathBuf>, CmdError> {
    let vfs = Arc::clone(&core.services().vfs);
    let mut dirs: Vec<PathBuf> = Vec::new();
    for path in answer {
        let dir = normalize(&path);
        let kind = vfs.stat(&dir).await.map(|stat| stat.kind);
        if !matches!(kind, Ok(ned_platform::fs::FileKind::Dir)) {
            return Err(CmdError::user(format!("{} is not a directory", dir.display())));
        }
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    if dirs.is_empty() {
        return Err(CmdError::user("No directory given"));
    }
    Ok(dirs)
}

fn find_project(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (root, asker) = project_root(&core, &inv).await?;
        find_in(&core, &inv, asker, root).await
    })
}

fn find_here(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let here = buffer_dir(&core, &inv)?;
        find_in(&core, &inv, Asker::of(&inv), here).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    warm::install(reg);
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAME),
            build: Rc::new(build),
        },
    )?;
    command(
        reg,
        "file.find_project",
        "Find files by name in the current project (fd).\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.",
        find_project,
    )?;
    command(
        reg,
        "file.find_here",
        "Find files by name below the current directory (fd).\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.",
        find_here,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(words: &[&str]) -> Vec<Arc<str>> {
        words.iter().map(|w| Arc::from(*w)).collect()
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn ignore_switch_is_distinct_from_an_exclusion_pattern() {
        assert_eq!(ignore_mode(&options(&["-I"])), IgnoreMode::None);
        assert_eq!(ignore_mode(&options(&["-E", "-I"])), IgnoreMode::Standard);
    }

    #[test]
    fn opening_a_remote_search_never_starts_a_local_walk() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let ctx = PickerContext {
                view,
                buffer: ed.views[view].buffer,
                dir: PathBuf::from("/ssh:host:/work"),
                default: None,
                seed: None,
            };
            ed.ext.remove::<Listings>();
            let _spec = build(cx, &ctx).expect("remote file picker");
            assert!(cx.editor().ext.get::<Listings>().is_none());
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test's fixture, made on the test's thread"
    )]
    fn types_list_what_fd_lists() {
        if !ned_platform::test_tools::unix_only(
            "Execute bits and a symlink: Windows marks programs by extension and needs a privilege for a link.",
        ) {
            return;
        }
        use ned_platform::fs::ops;
        let tree = Tree::new("types", &["run.sh", "data.txt", "empty.txt", "full/x.txt"]);
        let at = |name: &str| tree.0.join(name);
        for (name, text) in [
            ("run.sh", "#!/bin/sh\n"),
            ("data.txt", "data\n"),
            ("full/x.txt", "x\n"),
        ] {
            std::fs::write(at(name), text).expect("a file");
        }
        ops::set_permissions(&at("run.sh"), 0o755).expect("chmod");
        std::fs::create_dir(at("hollow")).expect("a directory");
        ops::symlink(Path::new("run.sh"), &at("link")).expect("a link");
        let never = CancelToken::never();
        let arena = arena(&tree.0);
        let listed = |types: &[&str]| {
            let flags = Flags::parse(&options(types)).expect("valid types");
            let query = Query::new(&[], flags, Syntax::Ned).expect("a query");
            let mut paths: Vec<&str> = filter(&arena, &query, None, &never)
                .expect("filtered")
                .names
                .iter()
                .map(|&i| arena.listing.path(i as usize))
                .collect();
            paths.sort_unstable();
            paths.join(" ")
        };
        assert_eq!(listed(&["-tf"]), "data.txt empty.txt full/x.txt run.sh");
        assert_eq!(listed(&["-tx"]), "run.sh", "x: the executable files");
        assert_eq!(
            listed(&["-td", "-tx"]),
            "full hollow run.sh",
            "and with d the searchable directories"
        );
        assert_eq!(
            listed(&["--type=executable", "-tl"]),
            "link run.sh",
            "and links to them"
        );
        assert_eq!(
            listed(&["-te"]),
            "empty.txt hollow",
            "e: empty files and directories"
        );
        assert_eq!(
            listed(&["-tf", "-t", "empty"]),
            "empty.txt",
            "e with f: the empty files"
        );
        assert_eq!(listed(&["-tl"]), "link");
        assert_eq!(listed(&["-ts", "-tp"]), "", "no socket, no pipe");
    }

    struct Tree(PathBuf);

    impl Tree {
        #[expect(
            clippy::disallowed_methods,
            reason = "a test's fixture, made on the test's thread"
        )]
        fn new(name: &str, files: &[&str]) -> Tree {
            let temp = std::env::temp_dir();
            let root = temp.join(format!("ned-fd-{name}-{}", std::process::id()));
            for file in files {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
                std::fs::write(&path, b"").expect("a file");
            }
            Tree(normalize(&root))
        }
    }

    impl Drop for Tree {
        #[expect(
            clippy::disallowed_methods,
            reason = "a test's fixture, removed on the test's thread"
        )]
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn arena(root: &Path) -> Arc<Arena> {
        let listing =
            Listing::build(root, IgnoreMode::Standard, None, &CancelToken::never()).expect("walked");
        Arc::new(Arena::build(Arc::new(listing)))
    }

    #[test]
    fn words_match_the_names_then_the_paths() {
        let tree = Tree::new(
            "paths",
            &[
                "a/b/c/d/file",
                "x/filea",
                "file/a.txt",
                "src/profile.rs",
                "doc/readme",
            ],
        );
        let never = CancelToken::never();
        let arena = arena(&tree.0);
        let query = |typed: &[&str]| {
            Query::new(&words(typed), Flags::parse(&[]).expect("flags"), Syntax::Ned).expect("a query")
        };
        let paths = |ids: &[u32]| {
            let mut paths: Vec<&str> = ids.iter().map(|&i| arena.listing.path(i as usize)).collect();
            paths.sort_unstable();
            paths
        };
        let listed = |typed: &[&str]| {
            let hits = filter(&arena, &query(typed), None, &never).expect("filtered");
            (paths(&hits.names), paths(&hits.paths))
        };
        let none: Vec<&str> = Vec::new();
        assert_eq!(
            listed(&["file", "a"]),
            (vec!["x/filea"], vec!["a/b/c/d/file", "file/a.txt"])
        );
        assert_eq!(
            listed(&["file"]),
            (
                vec!["a/b/c/d/file", "src/profile.rs", "x/filea"],
                vec!["file/a.txt"]
            )
        );
        assert_eq!(
            listed(&["doc"]),
            (none.clone(), vec!["doc/readme"]),
            "by a directory's word"
        );
        assert_eq!(
            listed(&["c/d"]),
            (none, vec!["a/b/c/d/file"]),
            "a word with a `/`"
        );
        for (before, after, first) in [(&["fil"][..], &["file"][..], 0), (&["file"], &["file", "a"], 1)] {
            let earlier = filter(&arena, &query(before), None, &never).expect("filtered");
            let narrowed = filter(&arena, &query(after), Some((&earlier, first)), &never).expect("filtered");
            assert_eq!(
                narrowed,
                filter(&arena, &query(after), None, &never).expect("filtered"),
                "{after:?}"
            );
        }
        let capped = |typed: &[&str]| Query {
            path_matches: Some(1),
            ..query(typed)
        };
        let earlier = filter(&arena, &capped(&["fil"]), None, &never).expect("filtered");
        assert_eq!(paths(&earlier.paths), ["file/a.txt"]);
        assert!(!earlier.cut, "the one file found by its path");
        let narrowed = filter(&arena, &capped(&["fil", "a"]), Some((&earlier, 1)), &never).expect("filtered");
        assert_eq!(
            narrowed,
            filter(&arena, &capped(&["fil", "a"]), None, &never).expect("filtered")
        );
        assert_eq!(paths(&narrowed.paths), ["file/a.txt"]);
        assert!(
            narrowed.cut,
            "a/b/c/d/file is left out, and the prompt's count says so"
        );
        let deep = (0..arena.listing.len())
            .find(|&i| arena.listing.path(i) == "a/b/c/d/file")
            .expect("listed");
        let file_a = query(&["file", "a"]);
        assert_eq!(
            matched_highlights(&file_a, |w| w.find_path(&arena, deep, false), 2).to_vec(),
            [2..3, 10..14],
            "the path's matches, shown from byte 2 on"
        );
    }

    #[test]
    fn full_path_words_match_the_absolute_path() {
        assert!(Flags::parse(&options(&["-p"])).expect("flags").full_path);
        assert!(
            Flags::parse(&options(&["-e", "rs", "--full-path"]))
                .expect("flags")
                .full_path
        );
        assert!(!Flags::parse(&options(&["-H"])).expect("flags").full_path);
        let tree = Tree::new("full", &["src/app/one.rs", "src/lib.rs", "doc/app.md"]);
        let never = CancelToken::never();
        let arena = arena(&tree.0);
        let listed = |typed: &[&str], flags: &[&str]| -> Vec<String> {
            let query = Query::new(
                &words(typed),
                Flags::parse(&options(flags)).expect("flags"),
                Syntax::Ned,
            )
            .expect("a query");
            let hits = filter(&arena, &query, None, &never).expect("filtered");
            assert!(
                hits.paths.is_empty() || flags.is_empty(),
                "`-p` matches in one part"
            );
            hits.names
                .iter()
                .chain(&hits.paths)
                .map(|&i| arena.listing.path(i as usize).to_owned())
                .collect()
        };
        // Anchor the patterns to avoid matching `AppData` in the Windows temp path.
        assert_eq!(listed(&["app/[^/]+$", "rs$"], &["-p"]), ["src/app/one.rs"]);
        assert_eq!(
            listed(&["app", "rs"], &[]),
            ["src/app/one.rs"],
            "by its path below the root"
        );
        assert!(
            listed(&["ned-fd-full"], &[]).is_empty(),
            "the root's name is no part of it"
        );
        assert_eq!(listed(&["^.+/doc/"], &["-p"]), ["doc/app.md"]);
        assert_eq!(
            listed(&["ned-fd-full"], &["-p"]).len(),
            3,
            "the root's name is in every path"
        );
        assert!(listed(&[r"/APP/one\.rs$"], &["-p"]).is_empty(), "smart case");
    }

    #[test]
    fn narrowed_queries_list_the_paths_a_query_from_scratch_lists() {
        let dirs = ["lib", "file", "doc/lib", "a/file", "src/doc"];
        let files: Vec<String> = dirs
            .iter()
            .flat_map(|dir| ["fa.txt", "lid.rs", "x"].map(|name| format!("{dir}/{name}")))
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let tree = Tree::new("narrow", &files);
        let never = CancelToken::never();
        let arena = arena(&tree.0);
        let query = |typed: &[&str], path_matches: usize| Query {
            path_matches: Some(path_matches),
            ..Query::new(&words(typed), Flags::parse(&[]).expect("flags"), Syntax::Ned).expect("a query")
        };
        let pairs: [(&[&str], &[&str], usize); 5] = [
            (&["f"], &["f", "d"], 1),
            (&["li"], &["lib"], 0),
            (&["d"], &["d", "x"], 1),
            (&["fi"], &["fil", "a"], 0),
            (&["l"], &["l", "f"], 1),
        ];
        for cap in 1..5 {
            for (before, after, first) in pairs {
                let earlier = filter(&arena, &query(before, cap), None, &never).expect("filtered");
                let narrowed =
                    filter(&arena, &query(after, cap), Some((&earlier, first)), &never).expect("filtered");
                let scratch = filter(&arena, &query(after, cap), None, &never).expect("filtered");
                assert_eq!(narrowed, scratch, "{before:?} to {after:?} at most {cap} by path");
                let dirs = scratch
                    .paths
                    .iter()
                    .filter(|&&i| arena.listing.kind(i as usize) == EntryKind::Dir);
                assert_eq!(dirs.count(), 0, "{after:?}");
            }
        }
    }
}
