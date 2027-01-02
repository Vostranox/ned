// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Anchor at the start of the path so typing `/` continues completion in the next directory.
//! Show cached words immediately and send new words from stale buffers in a second batch.
//! The keyword lists are copied from cape's `cape-keyword-list` (cape 20260927.2347, `cape-keyword.el`, GPL-3.0-or-later,
//! Copyright (C) 2021-2026 Free Software Foundation, Inc.), sorted.

use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ned_base::{BufferId, CancelToken, CpuPool, LanguageId, Pos, Prio, Version};
use ned_core::buffer::BufferKind;
use ned_core::files::visit;
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::syntax::languages::{languages, mode_language};
use ned_core::{CmdError, Cx, Editor};
use ned_platform::fs::{DirEntry, FileKind, Vfs};
use ned_text::Text;

use super::{CompletionProvider, CompletionRequest, ItemInfo, ItemKind, define_provider, is_symbol_char};
use crate::lock;
use crate::pickers::CHUNK;
use crate::source::{Candidate, CandidateBatch, CandidateSink};
use crate::symbol_index::{Symbol, SymbolAt, SymbolIndex, lookup_in};

pub const PATH_PRIORITY: i32 = 200;

pub const WORDS_PRIORITY: i32 = 100;

/// Byte limit for the backward scan on each path lookup.
const MAX_PATH: usize = 4096;

/// The limit on buffer words, starting with those near point, so filtering a key stays cheap.
const MAX_WORDS: usize = 5000;

/// The most bytes scanned from the start of a buffer to cache its symbols.
const MAX_SCAN: usize = 16 << 20;

const MAX_INDEXED: usize = 500;

/// Read extra definitions per language because several can share a name.
const INDEX_READ: usize = 8 * MAX_INDEXED;

/// Bytes scanned afresh on each side of point.
const WINDOW: usize = 64 << 10;

/// The fresh scan around point covers recent edits between full scans.
const RESCAN_AFTER: Duration = Duration::from_secs(2);

/// Time to start uncached scans before sending the first batch.
const FIRST_SCAN_BUDGET: Duration = Duration::from_millis(100);

fn in_text_buffer(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers
        .get(buffer)
        .is_some_and(|b| !matches!(b.kind, BufferKind::Prompt(_) | BufferKind::Terminal(_)))
}

fn is_path_char(c: char) -> bool {
    !c.is_whitespace()
        && !matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';'
        )
}

struct PathAt {
    dir: String,
    start: Pos,
    name: Range<Pos>,
}

fn path_at(text: &Text, pos: Pos) -> Option<PathAt> {
    let pos = pos.min(text.len());
    let from = text.floor_char_boundary(pos.saturating_sub(MAX_PATH));
    let before = text.slice(from..pos).to_cow();
    let start = before
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_path_char(*c))
        .last()
        .map_or(before.len(), |(i, _)| i);
    let path = &before[start..];
    let slash = path.rfind('/')?;
    Some(PathAt {
        dir: path[..=slash].to_owned(),
        start: from + start,
        name: from + start + slash + 1..pos,
    })
}

pub(super) fn resolve_dir(typed: &str, base: &Path) -> PathBuf {
    visit::resolve_path(base, Path::new(typed))
}

fn path_candidate(dir: &Path, entry: DirEntry) -> Candidate {
    let name = entry.name.to_string_lossy().into_owned();
    let path = dir.join(&entry.name);
    let candidate = if entry.stat.kind == FileKind::Dir {
        Candidate::new(format!("{name}/")).with_target(Target::Dir(path))
    } else {
        Candidate::new(name).with_target(Target::Location {
            file: FileRef::Path(path),
            at: LocPos::Byte(0),
            end: None,
        })
    };
    candidate.as_path()
}

fn stream_entries(dir: &Path, entries: Vec<DirEntry>, sink: &CandidateSink, cancel: &CancelToken) {
    let mut candidates: Vec<Candidate> = entries.into_iter().map(|e| path_candidate(dir, e)).collect();
    candidates.sort_by(|a, b| a.text.cmp(&b.text));
    stream_candidates(candidates, sink, cancel);
}

/// Run on the CPU pool because a full sink blocks until the core catches up.
pub(super) fn stream_candidates(candidates: Vec<Candidate>, sink: &CandidateSink, cancel: &CancelToken) {
    let mut rest = candidates.into_iter();
    loop {
        let batch: Vec<Candidate> = rest.by_ref().take(CHUNK).collect();
        if batch.is_empty() || cancel.is_cancelled() || sink.push_blocking(CandidateBatch(batch)).is_err() {
            return;
        }
    }
}

pub(super) fn list_entries(cx: &mut Cx<'_>, dir: PathBuf, cancel: CancelToken, sink: CandidateSink) {
    let (vfs, cpu) = (Arc::clone(&cx.services().vfs), cx.services().cpu.clone());
    cx.spawn(TaskScope::Detached, "complete.paths", move |_| {
        Box::pin(stream_dir(vfs, cpu, dir, cancel, sink))
    });
}

pub(super) async fn stream_dir(
    vfs: Arc<dyn Vfs>,
    cpu: CpuPool,
    dir: PathBuf,
    cancel: CancelToken,
    sink: CandidateSink,
) {
    let listed = ned_core::command::args::cancellable(&cancel, vfs.list_for_completion(&dir)).await;
    let Ok(Ok(entries)) = listed else {
        // An unreadable directory leaves completion to lower-priority providers.
        sink.close();
        return;
    };
    let job = cpu.run(Prio::Interactive, cancel, move |cancel| {
        stream_entries(&dir, entries, &sink, cancel);
        sink.close();
    });
    let _ = job.await;
}

struct Paths;

impl CompletionProvider for Paths {
    fn name(&self) -> &str {
        "path"
    }

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool {
        in_text_buffer(ed, buffer)
    }

    fn bounds(&self, ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Range<Pos>> {
        path_at(ed.buffers.get(buffer)?.text(), pos).map(|path| path.name)
    }

    fn anchor(&self, ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Pos> {
        path_at(ed.buffers.get(buffer)?.text(), pos).map(|path| path.start)
    }

    fn secondary_bounds(&self, ed: &Editor, req: &CompletionRequest, pos: Pos) -> Option<Range<Pos>> {
        let text = ed.buffers.get(req.buffer)?.text();
        let path = path_at(text, pos)?;
        let primary = path_at(text, req.prefix.start)?;
        (path.dir == primary.dir).then_some(path.name)
    }

    fn suffix(&self, typed: &str, after: &str, value: &str, partial: bool) -> Option<usize> {
        let boundary = |c| c == '/' || !is_path_char(c);
        let mut end = after.find(boundary).unwrap_or(after.len());
        let name = value.strip_suffix('/').unwrap_or(value);

        // A known filename can itself contain spaces or punctuation. Reuse
        // those only when the whole ending matches up to another boundary.
        if name.chars().any(boundary) {
            for (at, _) in name.char_indices().skip(typed.chars().count()) {
                let tail = &name[at..];
                if tail.len() <= end {
                    break;
                }
                if let Some(rest) = after.strip_prefix(tail)
                    && rest.chars().next().is_none_or(boundary)
                {
                    end = tail.len();
                    break;
                }
            }
        }

        let reused = super::insert::reuse(typed, &after[..end], name, partial)?;
        if !partial && after[end..].starts_with('/') {
            // Keep the next component, and never turn it into a child of a file.
            return value.ends_with('/').then_some(reused + 1);
        }
        Some(reused)
    }

    fn complete(&self, cx: &mut Cx<'_>, req: CompletionRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let b = cx
            .editor()
            .buffers
            .get(req.buffer)
            .ok_or_else(|| CmdError::user("No buffer"))?;
        let path = path_at(b.text(), req.pos).ok_or_else(|| CmdError::user("No path here"))?;
        let dir = resolve_dir(&path.dir, &b.dir);
        list_entries(cx, dir, req.cancel, sink);
        Ok(())
    }
}

pub(super) struct Words;

// Word acceptance depends only on the spelling, even if a later batch finds
// the same name in a different buffer or in the index.
fn word_candidate(word: impl Into<Arc<str>>) -> Candidate {
    let text = word.into();
    Candidate::new(Arc::clone(&text)).with_key(text)
}

#[derive(Default)]
struct Kept {
    symbols: Arc<Mutex<Symbols>>,
    warming: Arc<AtomicBool>,
}

fn kept(ed: &mut Editor) -> &Kept {
    ed.ext.get_or_default::<Kept>()
}

pub(crate) fn prewarm(cx: &mut Cx<'_>, buffer: BufferId, pos: Pos) {
    let ed = cx.editor();
    let (symbols, warming) = {
        let kept = kept(ed);
        (Arc::clone(&kept.symbols), Arc::clone(&kept.warming))
    };
    if warming.load(Ordering::Acquire) {
        return;
    }
    let now = Instant::now();
    let stale: Vec<Scanned> = same_mode_texts(ed, buffer)
        .into_iter()
        .filter(|text| Symbols::stale(Symbols::kept(&symbols, text).as_ref(), text, now))
        .collect();
    if stale.is_empty() {
        return;
    }
    warming.store(true, Ordering::Release);
    let job = cx
        .services()
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |cancel| {
            for text in &stale {
                if cancel.is_cancelled() {
                    break;
                }
                Symbols::scan(&symbols, text, (text.buffer == buffer).then_some(pos));
            }
            warming.store(false, Ordering::Release);
        });
    cx.spawn(TaskScope::Detached, "complete.words_warm", move |_| {
        Box::pin(async move {
            let _ = job.await;
        })
    });
}

/// A second occurrence makes the word available even when point is inside the first.
struct CachedWord {
    text: Box<str>,
    only_at: Option<Pos>,
}

impl CachedWord {
    fn touches(&self, pos: Pos) -> bool {
        self.only_at
            .is_some_and(|at| (at..=at + self.text.len()).contains(&pos))
    }
}

/// A buffer's distinct symbols, in the order they first appear.
type Distinct = Arc<[CachedWord]>;

#[derive(Clone)]
struct Scan {
    version: Version,
    at: Instant,
    words: Distinct,
}

/// A scan is complete before insertion, so recovering a poisoned lock cannot expose a partial scan.
#[derive(Default)]
struct Symbols(HashMap<BufferId, Scan>);

impl Symbols {
    fn kept(this: &Mutex<Symbols>, text: &Scanned) -> Option<Scan> {
        lock(this).0.get(&text.buffer).cloned()
    }

    fn stale(kept: Option<&Scan>, text: &Scanned, now: Instant) -> bool {
        kept.is_none_or(|scan| scan.version != text.version && now.duration_since(scan.at) >= RESCAN_AFTER)
    }

    /// Exclude the unfinished word touching `typing` from the cache.
    fn scan(this: &Mutex<Symbols>, text: &Scanned, typing: Option<Pos>) -> Distinct {
        let end = text.text.floor_char_boundary(text.text.len().min(MAX_SCAN));
        let content = text.text.slice(0..end).to_cow();
        let mut seen = HashMap::<&str, usize>::new();
        let partial = text
            .text
            .chunks(end..text.text.len())
            .next()
            .and_then(|chunk| chunk.chars().next())
            .is_some_and(is_symbol_char);
        let mut words = Vec::<CachedWord>::new();
        for (at, word) in symbols(&content) {
            if partial && at + word.len() == end {
                break;
            }
            match seen.entry(word) {
                Entry::Vacant(entry) => {
                    entry.insert(words.len());
                    words.push(CachedWord {
                        text: word.into(),
                        only_at: Some(at),
                    });
                }
                Entry::Occupied(entry) => words[*entry.get()].only_at = None,
            }
        }
        if let Some(pos) = typing {
            words.retain(|word| !word.touches(pos));
        }
        let words: Distinct = words.into();
        let scan = Scan {
            version: text.version,
            at: Instant::now(),
            words: Arc::clone(&words),
        };
        let mut cache = lock(this);
        if cache
            .0
            .get(&text.buffer)
            .is_none_or(|old| old.version <= scan.version)
        {
            cache.0.insert(text.buffer, scan);
        }
        words
    }
}

struct Scanned {
    buffer: BufferId,
    version: Version,
    text: Text,
}

impl CompletionProvider for Words {
    fn name(&self) -> &str {
        "words"
    }

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool {
        in_text_buffer(ed, buffer)
    }

    fn suffix(&self, typed: &str, after: &str, value: &str, partial: bool) -> Option<usize> {
        super::word_suffix(typed, after, value, partial)
    }

    fn documentation(&self, ed: &Editor, candidate: &Candidate) -> Option<String> {
        let kind = candidate.group.as_deref()?;
        let place = match candidate.target.as_ref()? {
            Target::Location {
                file: FileRef::Path(path),
                ..
            } => visit::abbreviate(path),
            Target::Location {
                file: FileRef::Buffer(buffer),
                ..
            } => ed.buffers.get(*buffer)?.name().to_string(),
            _ => return None,
        };
        Some(format!("{kind} {} \u{2014} {place}", candidate.text))
    }

    fn info(&self, candidate: &Candidate) -> Option<ItemInfo> {
        let kind = ItemKind::from_name(candidate.group.as_deref()?)?;
        Some(ItemInfo {
            kind: Some(kind),
            ..ItemInfo::default()
        })
    }

    fn complete(&self, cx: &mut Cx<'_>, req: CompletionRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let ed = cx.editor();
        let b = ed
            .buffers
            .get(req.buffer)
            .ok_or_else(|| CmdError::user("No buffer"))?;
        let input = b.text().slice(req.prefix.clone()).to_cow();
        let prefix = super::first_word(&input).to_owned();
        let keywords = keywords_of(ed, req.buffer);
        let texts = same_mode_texts(ed, req.buffer);
        let live: HashSet<BufferId> = ed.buffers.iter().map(|(id, _)| id).collect();
        let language = Language::of(ed, req.buffer);
        let index = SymbolIndex::of(ed);
        let symbols = Arc::clone(&kept(ed).symbols);
        let pos = req.pos;
        let job = cx
            .services()
            .cpu
            .run(Prio::Interactive, req.cancel.clone(), move |cancel| {
                lock(&symbols).0.retain(|id, _| live.contains(id));
                let mut found = Found::new(&prefix, keywords);
                let stale = first_words(&mut found, pos, &texts, &symbols, (Instant::now(), cancel));
                let mut candidates: Vec<Candidate> = keywords.iter().map(|k| word_candidate(*k)).collect();
                candidates.extend(found.drain().map(word_candidate));
                let (symbols_at_prefix, limited) = indexed(&index, &prefix, &language);
                if found.is_full() || limited {
                    req.mark_incomplete();
                }
                for symbol in symbols_at_prefix {
                    if found.offer(&symbol.name) {
                        candidates.push(indexed_candidate(&symbol));
                    }
                }
                let _ = sink.push_blocking(CandidateBatch(candidates));
                late_words(&mut found, pos, &texts, &stale, &symbols, cancel);
                if found.is_full() {
                    req.mark_incomplete();
                }
                let late: Vec<Candidate> = found.drain().map(word_candidate).collect();
                if !late.is_empty() {
                    let _ = sink.push_blocking(CandidateBatch(late));
                }
                sink.close();
            });
        cx.spawn(TaskScope::Detached, "complete.words", move |_| {
            Box::pin(async move {
                let _ = job.await;
            })
        });
        Ok(())
    }
}

fn indexed(index: &SymbolIndex, prefix: &str, language: &Language) -> (Vec<Symbol>, bool) {
    let mut limited = false;
    let mut found: Vec<Symbol> = language
        .family
        .iter()
        .flat_map(|ours| {
            let matches = lookup_in(index, prefix, INDEX_READ, Some(*ours), |b| {
                language.buffers.get(&b).copied()
            });
            limited |= matches.len() == INDEX_READ;
            matches
        })
        .collect();
    if language.family.len() > 1 {
        found.sort_by(|a, b| a.name.cmp(&b.name));
    }
    let mut names = HashSet::new();
    let found: Vec<Symbol> = found
        .into_iter()
        .filter(|s| *s.name != *prefix && names.insert(Arc::clone(&s.name)))
        .take(MAX_INDEXED)
        .collect();
    limited |= found.len() == MAX_INDEXED;
    (found, limited)
}

/// A shared header can be detected as either C or C++.
const FAMILIES: [[&str; 2]; 1] = [["c", "cpp"]];

struct Language {
    family: Vec<LanguageId>,
    buffers: HashMap<BufferId, LanguageId>,
}

impl Language {
    fn of(ed: &Editor, buffer: BufferId) -> Language {
        let of = |major| mode_language(ed, major);
        let ours = ed.buffers.get(buffer).and_then(|b| of(b.major));
        let registry = languages(ed);
        let family = ours.map_or_else(Vec::new, |ours| {
            let named = |name: &&str| registry.by_name(name);
            FAMILIES
                .iter()
                .map(|members| members.iter().filter_map(named).collect::<Vec<_>>())
                .find(|ids| ids.contains(&ours))
                .unwrap_or_else(|| vec![ours])
        });
        Language {
            family,
            buffers: ed
                .buffers
                .iter()
                .filter_map(|(id, b)| Some((id, of(b.major)?)))
                .collect(),
        }
    }
}

fn indexed_candidate(symbol: &Symbol) -> Candidate {
    let target = match &symbol.at {
        SymbolAt::Buffer { buffer, pos } => Target::Location {
            file: FileRef::Buffer(*buffer),
            at: LocPos::Byte(*pos),
            end: None,
        },
        SymbolAt::File { path, pos } => Target::Location {
            file: FileRef::Path(path.to_path_buf()),
            at: LocPos::Byte(*pos),
            end: None,
        },
    };
    word_candidate(Arc::clone(&symbol.name))
        .with_group(Arc::clone(&symbol.kind))
        .with_target(target)
}

/// Keep the request buffer first. The word scans use point only in `texts[0]`.
fn same_mode_texts(ed: &Editor, buffer: BufferId) -> Vec<Scanned> {
    let Some(b) = ed.buffers.get(buffer) else {
        return Vec::new();
    };
    let major = b.major;
    let origin = ed
        .views
        .iter()
        .find(|(_, v)| v.buffer == buffer)
        .map(|(id, _)| id)
        .unwrap_or_default();
    let scanned = |b: &ned_core::buffer::Buffer| Scanned {
        buffer: b.id,
        version: b.version(),
        text: b.text().clone(),
    };
    let mut texts = vec![scanned(b)];
    texts.extend(
        ned_core::view::history::by_recency(ed, origin)
            .into_iter()
            .filter(|id| *id != buffer)
            .filter_map(|id| ed.buffers.get(id))
            .filter(|other| other.major == major && in_text_buffer(ed, other.id))
            .map(scanned),
    );
    texts
}

struct Found {
    folded: String,
    len: usize,
    seen: HashSet<Box<str>>,
    taken: usize,
    words: Vec<String>,
}

impl Found {
    fn new(prefix: &str, keywords: &[&str]) -> Found {
        Found {
            folded: prefix.to_lowercase(),
            len: prefix.len(),
            seen: keywords.iter().map(|k| Box::from(*k)).collect(),
            taken: 0,
            words: Vec::new(),
        }
    }

    fn wants(&self, word: &str) -> bool {
        word.len() > self.len && starts_folded(word, &self.folded)
    }

    fn take(&mut self, word: &str) {
        if !self.is_full() && self.wants(word) && self.offer(word) {
            self.taken += 1;
            self.words.push(word.to_owned());
        }
    }

    fn offer(&mut self, name: &str) -> bool {
        !self.seen.contains(name) && self.seen.insert(Box::from(name))
    }

    fn is_full(&self) -> bool {
        self.taken >= MAX_WORDS
    }

    fn drain(&mut self) -> std::vec::Drain<'_, String> {
        self.words.drain(..)
    }
}

/// Returns the indices of buffers to rescan after the first batch.
fn first_words(
    found: &mut Found,
    pos: Pos,
    texts: &[Scanned],
    kept: &Mutex<Symbols>,
    (now, cancel): (Instant, &CancelToken),
) -> Vec<usize> {
    let mut touching = None;
    if let Some(first) = texts.first() {
        let text = &first.text;
        let pos = pos.min(text.len());
        let from = text.floor_char_boundary(pos.saturating_sub(WINDOW));
        let to = text.floor_char_boundary(pos.saturating_add(WINDOW).min(text.len()));
        let content = text.slice(from..to).to_cow();
        // Skip words cut by the window.
        let whole =
            |at: usize, w: &str| (from == 0 || at > 0) && (to == text.len() || at + w.len() < content.len());
        let (before, after): (Vec<_>, Vec<_>) = symbols(&content)
            .filter(|(at, w)| whole(*at, w) && found.wants(w))
            .filter(|(at, w)| {
                if pos < from + at || pos > from + at + w.len() {
                    return true;
                }
                touching = Some((*w).to_owned());
                false
            })
            .partition(|(at, _)| from + at < pos);
        for (_, word) in before.into_iter().rev().chain(after) {
            found.take(word);
        }
    }
    let mut stale = Vec::new();
    for (i, text) in texts.iter().enumerate() {
        if cancel.is_cancelled() || found.is_full() {
            break;
        }
        let (words, current) = match Symbols::kept(kept, text) {
            Some(scan) => {
                if Symbols::stale(Some(&scan), text, now) {
                    stale.push(i);
                }
                (scan.words, scan.version == text.version)
            }
            // Prefer buffer words to indexed names while the first batch can still arrive promptly.
            None if now.elapsed() >= FIRST_SCAN_BUDGET => {
                stale.push(i);
                continue;
            }
            None => (Symbols::scan(kept, text, (i == 0).then_some(pos)), true),
        };
        for word in words.iter() {
            if found.is_full() {
                break;
            }
            // A recent edit can have moved the only occurrence since the last scan.
            let at_point = match i {
                0 if current => word.touches(pos),
                0 => word.only_at.is_some() && touching.as_deref() == Some(&*word.text),
                _ => false,
            };
            if !at_point {
                found.take(&word.text);
            }
        }
    }
    stale
}

fn late_words(
    found: &mut Found,
    pos: Pos,
    texts: &[Scanned],
    stale: &[usize],
    kept: &Mutex<Symbols>,
    cancel: &CancelToken,
) {
    for &i in stale {
        if cancel.is_cancelled() {
            return;
        }
        let Some(text) = texts.get(i) else {
            continue;
        };
        // A stale scan can fill every request by itself. Refresh it even when its
        // replacements must wait for the next request. Cold buffers can wait.
        if found.is_full() && Symbols::kept(kept, text).is_none() {
            continue;
        }
        let words = Symbols::scan(kept, text, (i == 0).then_some(pos));
        for word in words.iter() {
            if found.is_full() {
                break;
            }
            found.take(&word.text);
        }
    }
}

fn symbols(content: &str) -> impl Iterator<Item = (usize, &str)> {
    let bytes = content.as_bytes();
    let mut at = 0;
    std::iter::from_fn(move || {
        while at < bytes.len() && !symbol_at(content, at).0 {
            at += symbol_at(content, at).1;
        }
        if at >= bytes.len() {
            return None;
        }
        let start = at;
        while at < bytes.len() {
            let (symbol, len) = symbol_at(content, at);
            if !symbol {
                break;
            }
            at += len;
        }
        Some((start, &content[start..at]))
    })
}

fn symbol_at(content: &str, at: usize) -> (bool, usize) {
    let byte = content.as_bytes()[at];
    if byte.is_ascii() {
        return (byte.is_ascii_alphanumeric() || byte == b'_', 1);
    }
    content[at..]
        .chars()
        .next()
        .map_or((false, 1), |c| (is_symbol_char(c), c.len_utf8()))
}

fn starts_folded(word: &str, folded: &str) -> bool {
    let mut chars = word.chars().flat_map(char::to_lowercase);
    folded.chars().all(|f| chars.next() == Some(f))
}

fn keywords_of(ed: &Editor, buffer: BufferId) -> &'static [&'static str] {
    let mut mode = ed.buffers.get(buffer).map(|b| b.major);
    while let Some(id) = mode {
        let Some(def) = ed.reg.modes.get(id) else {
            break;
        };
        if let Some(list) = keywords(&def.name) {
            return list;
        }
        mode = def.parent;
    }
    &[]
}

fn keywords(mode: &str) -> Option<&'static [&'static str]> {
    let list: &'static [&'static str] = match mode {
        "c" => &C_KEYWORDS,
        "cpp" => &CPP_KEYWORDS,
        "rust" => &RUST_KEYWORDS,
        "python" => &PYTHON_KEYWORDS,
        "go" => &GO_KEYWORDS,
        "lua" => &LUA_KEYWORDS,
        "bash" | "sh" => &SH_KEYWORDS,
        _ => return None,
    };
    Some(list)
}

const C_KEYWORDS: [&str; 49] = [
    "_Alignas",
    "_Alignof",
    "_Atomic",
    "_Bool",
    "_Complex",
    "_Decimal128",
    "_Decimal32",
    "_Decimal64",
    "_Generic",
    "_Imaginary",
    "_Noreturn",
    "_Static_assert",
    "_Thread_local",
    "__asm__",
    "asm",
    "auto",
    "break",
    "case",
    "char",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extern",
    "float",
    "for",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "register",
    "restrict",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "struct",
    "switch",
    "typedef",
    "union",
    "unsigned",
    "void",
    "volatile",
    "while",
];

const CPP_KEYWORDS: [&str; 101] = [
    "alignas",
    "alignof",
    "and",
    "and_eq",
    "asm",
    "atomic_cancel",
    "atomic_commit",
    "atomic_noexcept",
    "auto",
    "bitand",
    "bitor",
    "bool",
    "break",
    "case",
    "catch",
    "char",
    "char16_t",
    "char32_t",
    "char8_t",
    "class",
    "co_await",
    "co_return",
    "co_yield",
    "compl",
    "concept",
    "const",
    "const_cast",
    "consteval",
    "constexpr",
    "constinit",
    "continue",
    "decltype",
    "default",
    "delete",
    "do",
    "double",
    "dynamic_cast",
    "else",
    "enum",
    "explicit",
    "export",
    "extern",
    "false",
    "final",
    "float",
    "for",
    "friend",
    "goto",
    "if",
    "import",
    "inline",
    "int",
    "long",
    "module",
    "mutable",
    "namespace",
    "new",
    "noexcept",
    "not",
    "not_eq",
    "nullptr",
    "operator",
    "or",
    "or_eq",
    "override",
    "private",
    "protected",
    "public",
    "reflexpr",
    "register",
    "reinterpret_cast",
    "requires",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "static_assert",
    "static_cast",
    "struct",
    "switch",
    "synchronized",
    "template",
    "this",
    "thread_local",
    "throw",
    "true",
    "try",
    "typedef",
    "typeid",
    "typename",
    "union",
    "unsigned",
    "using",
    "virtual",
    "void",
    "volatile",
    "wchar_t",
    "while",
    "xor",
    "xor_eq",
];

const RUST_KEYWORDS: [&str; 37] = [
    "Self", "as", "box", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn",
    "for", "if", "impl", "in", "let", "loop", "macro", "match", "mod", "move", "mut", "pub", "ref", "return",
    "self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while",
];

const PYTHON_KEYWORDS: [&str; 39] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "case", "class", "continue",
    "def", "del", "elif", "else", "except", "exec", "finally", "for", "from", "global", "if", "import", "in",
    "is", "lambda", "match", "nonlocal", "not", "or", "pass", "print", "raise", "return", "try", "while",
    "with", "yield",
];

const GO_KEYWORDS: [&str; 63] = [
    "append",
    "bool",
    "break",
    "byte",
    "cap",
    "case",
    "chan",
    "close",
    "complex",
    "complex128",
    "complex64",
    "const",
    "continue",
    "copy",
    "default",
    "defer",
    "delete",
    "else",
    "error",
    "fallthrough",
    "false",
    "float32",
    "float64",
    "for",
    "func",
    "go",
    "goto",
    "if",
    "imag",
    "import",
    "int",
    "int16",
    "int32",
    "int64",
    "int8",
    "interface",
    "len",
    "make",
    "map",
    "new",
    "nil",
    "package",
    "panic",
    "print",
    "println",
    "range",
    "real",
    "recover",
    "return",
    "rune",
    "select",
    "string",
    "struct",
    "switch",
    "true",
    "type",
    "uint",
    "uint16",
    "uint32",
    "uint64",
    "uint8",
    "uintptr",
    "var",
];

const LUA_KEYWORDS: [&str; 22] = [
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in", "local",
    "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

const SH_KEYWORDS: [&str; 31] = [
    "break", "case", "continue", "do", "done", "elif", "else", "esac", "eval", "exec", "exit", "export",
    "false", "fi", "for", "function", "if", "in", "readonly", "return", "set", "shift", "test", "then",
    "time", "times", "trap", "true", "unset", "until", "while",
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_provider(reg, PATH_PRIORITY, Rc::new(Paths))?;
    define_provider(reg, WORDS_PRIORITY, Rc::new(Words))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_target_keeps_the_directory_entry_name() {
        let name = ned_platform::test_tools::not_unicode("a", "b");
        let dir = Path::new("src");
        let candidate = path_candidate(
            dir,
            DirEntry {
                name: name.clone(),
                stat: ned_platform::fs::Stat {
                    kind: FileKind::Dir,
                    ..Default::default()
                },
                link_target: None,
            },
        );
        assert!(matches!(candidate.target, Some(Target::Dir(p)) if p == dir.join(name)));
    }

    fn scanned(texts: &[&str]) -> Vec<Scanned> {
        texts
            .iter()
            .enumerate()
            .map(|(i, text)| Scanned {
                buffer: BufferId::from(slotmap::KeyData::from_ffi(u64::try_from(i).expect("small") + 1)),
                version: Version::default(),
                text: Text::from(*text),
            })
            .collect()
    }

    fn words(
        prefix: &str,
        pos: Pos,
        texts: &[Scanned],
        kept: &Mutex<Symbols>,
        now: Instant,
    ) -> (Vec<String>, Vec<String>) {
        let mut found = Found::new(prefix, &[]);
        let cancel = CancelToken::detached();
        let stale = first_words(&mut found, pos, texts, kept, (now, &cancel));
        let first = found.drain().collect();
        late_words(&mut found, pos, texts, &stale, kept, &cancel);
        (first, found.drain().collect())
    }

    #[test]
    fn indexed_names_report_both_limits_even_when_definitions_share_a_name() {
        let index = SymbolIndex::default();
        let language = Language {
            family: vec![LanguageId(1)],
            buffers: HashMap::new(),
        };
        let path: Arc<Path> = Arc::from(Path::new("/p/a.rs"));
        for (count, distinct) in [(MAX_INDEXED + 1, MAX_INDEXED + 1), (INDEX_READ, 1), (2, 1)] {
            let symbols = (0..count)
                .map(|pos| Symbol {
                    name: format!("item{}", pos % distinct).into(),
                    kind: "function".into(),
                    container: Arc::from([]),
                    at: SymbolAt::File {
                        path: Arc::clone(&path),
                        pos,
                    },
                    source: crate::symbol_index::SymbolSource::Indexed,
                })
                .collect();
            index.set_file(Arc::clone(&path), language.family[0], symbols);
            let (names, limited) = indexed(&index, "item", &language);
            assert_eq!(names.len(), distinct.min(MAX_INDEXED));
            assert_eq!(limited, count >= INDEX_READ || distinct >= MAX_INDEXED);
        }
    }

    #[test]
    fn a_cold_buffer_after_the_deadline_joins_the_late_batch() {
        let kept = Mutex::new(Symbols::default());
        let texts = scanned(&["forest fo", "fork"]);
        let started = Instant::now() - FIRST_SCAN_BUDGET;
        let (first, late) = words("fo", 9, &texts, &kept, started);
        assert_eq!(first, ["forest"]);
        assert_eq!(late, ["fork"]);
    }

    #[test]
    fn a_full_batch_still_refreshes_the_stale_scan_that_filled_it() {
        let kept = Mutex::new(Symbols::default());
        let old = (0..MAX_WORDS).map(|i| format!("item{i} ")).collect::<String>();
        let mut texts = scanned(&["item", &old]);
        Symbols::scan(&kept, &texts[1], None);
        texts[1].version = texts[1].version.next();
        texts[1].text = Text::from("itemNew");
        let now = Instant::now() + RESCAN_AFTER;
        assert_eq!(words("item", 4, &texts, &kept, now).0.len(), MAX_WORDS);
        assert_eq!(words("item", 4, &texts, &kept, now).0, ["itemNew"]);
    }

    #[test]
    fn a_warm_scan_excludes_only_the_sole_occurrence_at_point() {
        let kept = Mutex::new(Symbols::default());
        let mut texts = scanned(&["forest fork fo"]);
        let _ = words("fo", 14, &texts, &kept, Instant::now());
        assert_eq!(words("for", 3, &texts, &kept, Instant::now()).0, ["fork"]);
        texts[0].text = Text::from("shifted forest fork fo");
        texts[0].version = texts[0].version.next();
        assert_eq!(words("for", 11, &texts, &kept, Instant::now()).0, ["fork"]);

        let far = format!("forest{}forest fo", " ".repeat(WINDOW));
        for texts in [scanned(&[&far]), scanned(&["forest fo", "forest"])] {
            let kept = Mutex::new(Symbols::default());
            let _ = words("fo", texts[0].text.len(), &texts, &kept, Instant::now());
            assert_eq!(words("for", 3, &texts, &kept, Instant::now()).0, ["forest"]);
        }
    }

    fn names(words: &[CachedWord]) -> Vec<&str> {
        words.iter().map(|word| word.text.as_ref()).collect()
    }

    #[test]
    fn truncated_and_late_scans_do_not_publish_bad_words() {
        let kept = Mutex::new(Symbols::default());
        let old = scanned(&[&format!("old {}cuté", " ".repeat(MAX_SCAN - 7))]);
        let mut new = scanned(&["new"]);
        new[0].version = old[0].version.next();
        Symbols::scan(&kept, &new[0], None);
        assert_eq!(names(&Symbols::scan(&kept, &old[0], None)), ["old"]);
        assert_eq!(
            names(&Symbols::kept(&kept, &new[0]).expect("cached").words),
            ["new"]
        );
    }

    #[test]
    fn the_window_cuts_no_word_and_the_typed_word_is_not_kept() {
        // Cache empty scans to isolate the window around point.
        let window = |found: &mut Found, pos: Pos, texts: &[Scanned]| {
            let kept = Mutex::new(Symbols::default());
            for text in texts {
                let scan = Scan {
                    version: text.version,
                    at: Instant::now(),
                    words: Arc::from([]),
                };
                lock(&kept).0.insert(text.buffer, scan);
            }
            first_words(
                found,
                pos,
                texts,
                &kept,
                (Instant::now(), &CancelToken::detached()),
            );
        };
        let far = format!("wordy{} wo", " ".repeat(WINDOW));
        let mut found = Found::new("wo", &[]);
        window(&mut found, far.len(), &scanned(&[&far]));
        assert!(found.drain().next().is_none(), "`wordy` is beyond the window");
        let cut = format!("wordy{}", " ".repeat(WINDOW - 3));
        let mut found = Found::new("rd", &[]);
        window(&mut found, cut.len(), &scanned(&[&cut]));
        assert!(found.drain().next().is_none(), "`rdy` is a cut word");
        let mut found = Found::new("for", &[]);
        window(&mut found, 3, &scanned(&["forest fork"]));
        assert_eq!(found.drain().collect::<Vec<_>>(), ["fork"]);
        let texts = scanned(&["wonder wo"]);
        let kept = Mutex::new(Symbols::default());
        let (_, late) = words("wo", 9, &texts, &kept, Instant::now());
        assert_eq!(late, Vec::<String>::new(), "wonder came at once");
        let words = Symbols::kept(&kept, &texts[0]).expect("scanned").words;
        assert_eq!(names(&words), ["wonder"], "`wo` is being typed");
    }
}
