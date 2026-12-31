// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Definitions from open buffers and indexed files. Edits leave the last outline in place
//! until the next refresh. Call [`refresh`] when positions must match the current text.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::ops::{Bound, Range};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, Deferred, LanguageId, ModeId, Pos, Prio, UnitId, Version};
use ned_core::buffer::{Buffer, BufferFlags};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::files::visit::{RENAMED, VISITED};
use ned_core::project::ProjectRoot;
use ned_core::project::links::{Member, Members};
use ned_core::project::root::{cached_root, dir_name};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::state::{self, Tag};
use ned_core::{AsyncCx, Callback, CmdError, Cx, Editor, TaskScope, Value};
use ned_platform::fs::Stat;
use ned_platform::fs::ssh::is_remote;
use ned_search::grep::GrepHit;
use ned_search::grep::{GrepBatch, GrepOptions, GrepQuery};
use ned_search::regex::{CaseMode, Context, Matcher, Pattern, Syntax};
use ned_search::walk::WalkError;
use ned_text::Text;
use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SymbolSource {
    Tags,
    Indexed,
    Lsp,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SymbolAt {
    Buffer {
        buffer: BufferId,
        /// The byte offset of the name.
        pos: Pos,
    },
    File {
        /// The file's absolute path.
        path: Arc<Path>,
        /// The byte offset of the name in the file.
        pos: Pos,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Symbol {
    pub name: Arc<str>,
    /// The tags capture's suffix or the LSP kind's name.
    pub kind: Arc<str>,
    /// The enclosing definitions' names, outermost first (`impl Foo` › `fn bar`).
    pub container: Arc<[Arc<str>]>,
    pub at: SymbolAt,
    pub source: SymbolSource,
}

impl Symbol {
    pub fn of_tag(buffer: BufferId, tag: &Tag) -> Symbol {
        Symbol {
            name: Arc::clone(&tag.name),
            kind: Arc::clone(&tag.kind),
            container: Arc::clone(&tag.path),
            at: SymbolAt::Buffer {
                buffer,
                pos: tag.name_range.start,
            },
            source: SymbolSource::Tags,
        }
    }

    pub fn path(&self) -> Option<&Arc<Path>> {
        match &self.at {
            SymbolAt::File { path, .. } => Some(path),
            SymbolAt::Buffer { .. } => None,
        }
    }
}

pub struct IndexedMember {
    /// The nearest watched ancestor, including the directory itself.
    pub nearest: fn(&Editor, &Path) -> Option<PathBuf>,
    pub contains: fn(&Editor, &Path, &Path) -> bool,
}

impl IndexedMember {
    /// After project discovery, use its root or the nearest explicit index without a marker.
    pub fn root(ed: &Editor, dir: &Path) -> Option<ProjectRoot> {
        cached_root(ed, dir).flatten().or_else(|| {
            let dir = (ed.ext.get::<Self>()?.nearest)(ed, dir)?;
            Some(ProjectRoot {
                name: dir_name(&dir),
                dir,
            })
        })
    }

    /// Include links and files explicitly indexed outside the root. Without a marker,
    /// buffers also belong to their nearest explicit index.
    pub fn buffers<'a>(
        ed: &'a Editor,
        root: &'a Path,
        indexed: impl Fn(&Path) -> bool + 'a,
    ) -> impl Fn(BufferId) -> Option<Member> + 'a {
        let members = cached_root(ed, root).flatten().map(|_| Members::of(ed, root));
        move |id| {
            let b = ed.buffers.get(id)?;
            let member = match &members {
                Some(members) => members.member(id),
                None => Self::root(ed, &b.dir)
                    .filter(|r| r.dir == root)
                    .map(|_| Member::Own),
            };
            member.or_else(|| {
                b.file
                    .as_ref()
                    .filter(|f| indexed(&f.path))
                    .map(|_| Member::External)
            })
        }
    }
}

struct BufferEntry {
    major: ModeId,
    version: Version,
    source: SymbolSource,
    names: Deferred<BufferNames>,
}

/// Staging owns its name rows until publication. A cancelled refresh, replacement
/// or kill retires them on the reaper, even if the awaiting task was dropped.
struct BufferNames {
    state: std::sync::Weak<RwLock<Entries>>,
    id: u64,
    symbols: Arc<[Symbol]>,
    /// Exact lookup also sees these tags, stored after the outline in the same generation.
    aliases: Vec<Symbol>,
}

impl Drop for BufferNames {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            let index = SymbolIndex { state };
            index.remove_names(self.id, 0, &self.symbols);
            index.remove_names(self.id, self.symbols.len(), &self.aliases);
        }
    }
}

/// A single project watch. A new watch of the same root has a distinct lifetime.
#[derive(Clone, Default)]
pub struct FileOwner(Arc<()>);

type ChangedPaths = Deferred<Mutex<BTreeSet<Arc<Path>>>>;

/// Files replaced or removed while a pass reads its inputs. Only readers keep the paths alive.
pub struct FileUpdates(Arc<ChangedPaths>);

impl FileUpdates {
    /// Takes the changes so the same pass can check again after rereading those files.
    pub fn take(&self) -> BTreeSet<Arc<Path>> {
        std::mem::take(&mut *crate::lock(&self.0))
    }
}

/// The modification time and a fingerprint of the size and file identity. Without
/// both a precise time and an identity, the fingerprint also covers the bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub mtime: Option<SystemTime>,
    pub fingerprint: u64,
}

impl Stamp {
    fn mix(bytes: &[u8], seed: u64) -> u64 {
        let mut hash = ned_platform::fs::FileHasher::new();
        hash.update(&seed.to_le_bytes());
        hash.update(bytes);
        hash.digest()
    }

    pub fn of(stat: &Stat) -> Stamp {
        let mut fingerprint = stat.len;
        if let Some(id) = stat.id {
            let identity = (u128::from(id.dev) << 64) | u128::from(id.ino);
            fingerprint = Self::mix(&identity.to_le_bytes(), fingerprint);
        }
        let entry = stat.entry_time.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        if let Some(time) = entry {
            fingerprint = Self::mix(&time.as_nanos().to_le_bytes(), fingerprint);
        }
        let precise = stat.has_exact_time() || entry.is_some_and(|t| t.subsec_nanos() != 0);
        let mtime = stat.mtime.filter(|_| stat.id.is_some() && precise);
        Stamp { mtime, fingerprint }
    }

    pub fn current(self, previous: Option<Stamp>) -> bool {
        self.mtime.is_some() && Some(self) == previous
    }

    pub fn needs_bytes(self) -> bool {
        self.mtime.is_none()
    }

    /// On a host, use the same sum we can ask it to send on the next pass.
    pub fn observed(self, path: &Path, bytes: &[u8]) -> Self {
        if self.needs_bytes() && is_remote(path) {
            self.with_bytes(ned_core::project::sha256::hex(bytes).as_bytes())
        } else {
            self.with_bytes(bytes)
        }
    }

    /// Use the bytes the parser saw so the stamp and definitions describe the same revision.
    pub fn with_bytes(mut self, bytes: &[u8]) -> Self {
        if self.needs_bytes() {
            self.fingerprint = Self::mix(bytes, self.fingerprint);
        }
        self
    }
}

struct FileEntry {
    owners: SmallVec<[FileOwner; 1]>,
    id: u64,
    stamp: Option<Stamp>,
    language: LanguageId,
    symbols: Arc<[Symbol]>,
}

struct Visit {
    buffer: BufferId,
    clean: Option<Stamp>,
}

impl Visit {
    fn matches(&self, file: &FileEntry) -> bool {
        self.clean.is_some() && self.clean == file.stamp
    }
}

#[derive(Default)]
struct Entries {
    buffers: FxHashMap<BufferId, BufferEntry>,
    files: BTreeMap<Arc<Path>, FileEntry>,
    readers: Vec<std::sync::Weak<ChangedPaths>>,
    /// Visits can start before a buffer's first outline, or before its file is indexed.
    paths: FxHashMap<BufferId, Arc<Path>>,
    visited: FxHashMap<Arc<Path>, Visit>,
    next: u64,
    /// Entry id and ordinal preserve insertion order and allow direct removal of repeated names.
    names: BTreeMap<(Arc<str>, u64, usize), Symbol>,
}

impl std::fmt::Debug for Entries {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entries")
            .field("buffers", &self.buffers.len())
            .field("files", &self.files.len())
            .field("names", &self.names.len())
            .finish()
    }
}

impl Entries {
    fn changed(&mut self, path: &Arc<Path>) {
        self.readers.retain(|reader| {
            let Some(paths) = reader.upgrade() else {
                return false;
            };
            crate::lock(&paths).insert(Arc::clone(path));
            true
        });
    }

    fn allocate(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn add_names(&mut self, id: u64, start: usize, symbols: &[Symbol]) {
        for (i, symbol) in symbols.iter().enumerate() {
            self.names
                .insert((Arc::clone(&symbol.name), id, start + i), symbol.clone());
        }
    }

    fn remove_names(&mut self, id: u64, start: usize, symbols: &[Symbol]) {
        for (i, symbol) in symbols.iter().enumerate() {
            self.names.remove(&(Arc::clone(&symbol.name), id, start + i));
        }
    }

    /// Only the current generation is visible, even while its replacement is staged.
    /// Prefix searches require an outline row. Exact searches also accept aliases.
    fn listed(
        &self,
        id: u64,
        symbol: &Symbol,
        language: Option<LanguageId>,
        outline_row: Option<usize>,
    ) -> bool {
        match &symbol.at {
            SymbolAt::Buffer { buffer, .. } => self.buffers.get(buffer).is_some_and(|b| {
                b.names.id == id && outline_row.is_none_or(|row| row < b.names.symbols.len())
            }),
            SymbolAt::File { path, .. } => self.files.get(path).is_some_and(|file| {
                file.id == id
                    && language.is_none_or(|l| l == file.language)
                    && self.visited.get(path).is_none_or(|visit| {
                        // Completion only needs the name. A jump needs the same text.
                        !self.buffers.contains_key(&visit.buffer)
                            && (outline_row.is_some() || visit.matches(file))
                    })
            }),
        }
    }

    fn bind(&mut self, buffer: BufferId, path: Option<&Path>, clean: Option<Stamp>) {
        if self.paths.get(&buffer).map(AsRef::as_ref) == path {
            if let Some(visit) = path.and_then(|path| self.visited.get_mut(path))
                && visit.buffer == buffer
            {
                visit.clean = clean;
            }
            return;
        }
        if let Some(old) = self.paths.remove(&buffer)
            && self.visited.get(&old).is_some_and(|visit| visit.buffer == buffer)
        {
            self.visited.remove(&old);
        }
        if let Some(path) = path {
            let path = Arc::<Path>::from(path);
            self.paths.insert(buffer, Arc::clone(&path));
            self.visited.insert(path, Visit { buffer, clean });
        }
    }
}

const NAME_BATCH: usize = 128;

/// Scans release the lock between batches so the core can publish outlines during a lookup.
#[derive(Clone, Debug, Default)]
pub struct SymbolIndex {
    state: Arc<RwLock<Entries>>,
}

impl SymbolIndex {
    pub fn of(ed: &Editor) -> SymbolIndex {
        ed.ext.get::<SymbolIndex>().cloned().unwrap_or_default()
    }

    fn read(&self) -> RwLockReadGuard<'_, Entries> {
        self.state.read()
    }

    fn write(&self) -> RwLockWriteGuard<'_, Entries> {
        self.state.write()
    }

    pub fn definitions(&self, name: &str) -> Vec<Symbol> {
        let mut found = self.find_names(name, true, usize::MAX, None, |_| None);
        found.sort_by_key(|s| s.path().is_some());
        found
    }

    /// The scan resumes after the last examined key, including rejected names. A language
    /// filter can reject the entire project. The lock is released before calling `buffer_language`.
    fn find_names(
        &self,
        prefix: &str,
        exact: bool,
        limit: usize,
        language: Option<LanguageId>,
        buffer_language: impl Fn(BufferId) -> Option<LanguageId>,
    ) -> Vec<Symbol> {
        let mut start = Bound::Included((Arc::from(prefix), 0, 0));
        let mut found = Vec::new();
        let mut generations = Vec::new();
        let mut resumed = false;
        let mut batch = Vec::with_capacity(NAME_BATCH);
        while found.len() < limit {
            let entries = self.read();
            let mut last = None;
            let mut scanned = 0;
            for (key, symbol) in entries.names.range((start, Bound::Unbounded)).take(NAME_BATCH) {
                let name = &*key.0;
                if !name.starts_with(prefix) || (exact && name != prefix) {
                    break;
                }
                scanned += 1;
                last = Some(key);
                if entries.listed(key.1, symbol, language, (!exact).then_some(key.2)) {
                    batch.push((key.1, symbol.clone()));
                }
            }
            let more = last.filter(|_| scanned == NAME_BATCH).cloned();
            drop(entries);
            for (generation, symbol) in batch.drain(..) {
                if let (Some(lang), SymbolAt::Buffer { buffer, .. }) = (language, &symbol.at)
                    && buffer_language(*buffer) != Some(lang)
                {
                    continue;
                }
                if exact {
                    generations.push(generation);
                }
                found.push(symbol);
                if found.len() == limit {
                    break;
                }
            }
            let Some(last) = more else { break };
            start = Bound::Excluded(last);
            resumed = true;
        }
        if exact {
            let mut ids = generations.into_iter();
            found.retain_mut(|symbol| {
                let id = ids.next();
                if !resumed && symbol.path().is_none() {
                    return true;
                }
                // A newer generation can sort after the resume key of an earlier batch.
                let entries = self.read();
                if !id.is_some_and(|id| entries.listed(id, symbol, language, None)) {
                    return false;
                }
                // A verified disk hit belongs to the visiting buffer's projects and links.
                if let SymbolAt::File { path, pos } = &symbol.at
                    && let Some(visit) = entries.visited.get(path)
                {
                    symbol.at = SymbolAt::Buffer {
                        buffer: visit.buffer,
                        pos: *pos,
                    };
                }
                true
            });
        }
        found
    }

    pub fn buffer(&self, buffer: BufferId) -> Option<Arc<[Symbol]>> {
        self.read()
            .buffers
            .get(&buffer)
            .map(|e| Arc::clone(&e.names.symbols))
    }

    fn current(
        &self,
        buffer: BufferId,
        version: Version,
        major: ModeId,
        source: SymbolSource,
    ) -> Option<Arc<[Symbol]>> {
        self.read()
            .buffers
            .get(&buffer)
            .filter(|e| e.version == version && e.major == major && e.source == source)
            .map(|e| Arc::clone(&e.names.symbols))
    }

    /// The unvisited indexed files of `language` selected by `member`, by path.
    pub fn files_matching(
        &self,
        language: LanguageId,
        member: impl Fn(&Path) -> bool,
    ) -> Vec<(Arc<Path>, Arc<[Symbol]>)> {
        let mut found = Vec::new();
        self.visit_files(|path, lang, symbols, visited| {
            if !visited && lang == language && member(path) {
                found.push((Arc::clone(path), Arc::clone(symbols)));
            }
        });
        found
    }

    /// A project traversal can call back into project membership. The traversal releases
    /// the index lock between batches, before inspecting any other shared state.
    fn visit_files(&self, mut visit: impl FnMut(&Arc<Path>, LanguageId, &Arc<[Symbol]>, bool)) {
        let mut start = Bound::Unbounded;
        loop {
            let entries = self.read();
            let batch: Vec<_> = entries
                .files
                .range::<Arc<Path>, _>((start, Bound::Unbounded))
                .take(NAME_BATCH)
                .map(|(path, file)| {
                    (
                        Arc::clone(path),
                        file.language,
                        Arc::clone(&file.symbols),
                        entries.visited.contains_key(path),
                    )
                })
                .collect();
            drop(entries);
            for (path, language, symbols, visited) in &batch {
                visit(path, *language, symbols, *visited);
            }
            if batch.len() < NAME_BATCH {
                break;
            }
            start = Bound::Excluded(Arc::clone(&batch[NAME_BATCH - 1].0));
        }
    }

    pub fn file_count(&self) -> usize {
        self.read().files.len()
    }

    pub fn has_file(&self, path: &Path) -> bool {
        self.read().files.contains_key(path)
    }

    pub fn set_buffer(
        &self,
        buffer: BufferId,
        version: Version,
        major: ModeId,
        path: Option<Arc<Path>>,
        source: SymbolSource,
        symbols: Arc<[Symbol]>,
    ) {
        let id = self.begin_buffer(buffer, path.as_deref(), None);
        let names = self.stage_buffer(id, symbols, Vec::new());
        let _ = self.publish_buffer(
            buffer,
            BufferEntry {
                major,
                version,
                source,
                names,
            },
        );
    }

    fn begin_buffer(&self, buffer: BufferId, path: Option<&Path>, clean: Option<Stamp>) -> u64 {
        let mut entries = self.write();
        entries.bind(buffer, path, clean);
        entries.allocate()
    }

    fn stage_buffer(&self, id: u64, symbols: Arc<[Symbol]>, aliases: Vec<Symbol>) -> Deferred<BufferNames> {
        let names = Deferred::new(BufferNames {
            state: Arc::downgrade(&self.state),
            id,
            symbols,
            aliases,
        });
        self.add_names(id, 0, &names.symbols);
        self.add_names(id, names.symbols.len(), &names.aliases);
        names
    }

    fn publish_buffer(&self, buffer: BufferId, entry: BufferEntry) -> Option<Arc<[Symbol]>> {
        let mut entries = self.write();
        if entries
            .buffers
            .get(&buffer)
            .is_some_and(|old| old.names.id > entry.names.id)
        {
            return None;
        }
        let symbols = Arc::clone(&entry.names.symbols);
        let old = entries.buffers.insert(buffer, entry);
        drop(entries);
        drop(old);
        Some(symbols)
    }

    /// Losing the whole tree invalidates old positions. Keep the visit and any newer outline.
    fn discard_outline(&self, buffer: BufferId, id: u64) {
        let mut entries = self.write();
        if entries.buffers.get(&buffer).is_some_and(|old| old.names.id > id) {
            return;
        }
        let old = entries.buffers.remove(&buffer);
        drop(entries);
        drop(old);
    }

    /// Recheck the visit before using disk positions. The picker streams a visited
    /// file through its buffer alone, even when the index supplies the outline.
    pub(crate) fn disk_outline(&self, b: &Buffer) -> Option<Arc<[Symbol]>> {
        let path = b.file.as_ref()?.path.as_path();
        let mut entries = self.write();
        entries.bind(b.id, Some(path), clean_stamp(b));
        let file = entries.files.get(path)?;
        (!entries.buffers.contains_key(&b.id) && entries.visited.get(path)?.matches(file))
            .then(|| Arc::clone(&file.symbols))
    }

    /// Dropping the visit makes the file's indexed definitions visible again.
    pub fn forget_buffer(&self, buffer: BufferId) {
        let mut entries = self.write();
        entries.bind(buffer, None, None);
        let old = entries.buffers.remove(&buffer);
        drop(entries);
        drop(old);
    }

    pub fn file(&self, path: &Path, stamp: Option<Stamp>) -> Option<(LanguageId, Arc<[Symbol]>)> {
        self.read()
            .files
            .get(path)
            .filter(|file| stamp.is_none() || file.stamp == stamp)
            .map(|file| (file.language, Arc::clone(&file.symbols)))
    }

    /// Starts tracking competing publications before the first metadata read.
    pub fn watch_files(&self) -> FileUpdates {
        let paths = Arc::new(Deferred::new(Mutex::default()));
        let mut entries = self.write();
        entries.readers.retain(|reader| reader.strong_count() != 0);
        entries.readers.push(Arc::downgrade(&paths));
        FileUpdates(paths)
    }

    pub fn count<'a>(&self, paths: impl IntoIterator<Item = &'a Path>) -> (usize, usize) {
        paths
            .into_iter()
            .filter_map(|path| self.read().files.get(path).map(|file| file.symbols.len()))
            .fold((0, 0), |(files, definitions), count| {
                (files + 1, definitions + count)
            })
    }

    pub fn set_file(&self, path: Arc<Path>, language: LanguageId, symbols: Arc<[Symbol]>) {
        self.set_files([(path, language, symbols)]);
    }

    pub fn set_files(&self, files: impl IntoIterator<Item = (Arc<Path>, LanguageId, Arc<[Symbol]>)>) {
        self.replace_files(
            None,
            [],
            files
                .into_iter()
                .map(|(path, language, symbols)| (path, None, language, symbols)),
        );
    }

    /// Publishes a watch's changes. The index claims and releases paths under the same lock as
    /// the file swap so an overlapping watch cannot lose its definitions.
    pub fn replace_files<'a>(
        &self,
        owner: Option<&FileOwner>,
        removed: impl IntoIterator<Item = &'a Path>,
        files: impl IntoIterator<Item = (Arc<Path>, Option<Stamp>, LanguageId, Arc<[Symbol]>)>,
    ) {
        for path in removed {
            let old = {
                let mut entries = self.write();
                if let Some(owner) = owner {
                    let Some(entry) = entries.files.get_mut(path) else {
                        continue;
                    };
                    let Some(i) = entry.owners.iter().position(|o| Arc::ptr_eq(&o.0, &owner.0)) else {
                        continue;
                    };
                    entry.owners.swap_remove(i);
                    if !entry.owners.is_empty() {
                        continue;
                    }
                }
                let Some((path, old)) = entries.files.remove_entry(path) else {
                    continue;
                };
                entries.changed(&path);
                old
            };
            self.remove_names(old.id, 0, &old.symbols);
        }
        for (path, stamp, language, symbols) in files {
            let id = self.write().allocate();
            self.add_names(id, 0, &symbols);
            let old = {
                let mut entries = self.write();
                let mut owners = entries
                    .files
                    .get_mut(&path)
                    .map(|old| std::mem::take(&mut old.owners))
                    .unwrap_or_default();
                if let Some(owner) = owner
                    && !owners.iter().any(|o| Arc::ptr_eq(&o.0, &owner.0))
                {
                    owners.push(owner.clone());
                }
                entries.changed(&path);
                entries.files.insert(
                    path,
                    FileEntry {
                        owners,
                        id,
                        stamp,
                        language,
                        symbols,
                    },
                )
            };
            if let Some(old) = old {
                self.remove_names(old.id, 0, &old.symbols);
            }
        }
    }

    fn add_names(&self, id: u64, start: usize, symbols: &[Symbol]) {
        for (i, chunk) in symbols.chunks(NAME_BATCH).enumerate() {
            self.write().add_names(id, start + i * NAME_BATCH, chunk);
        }
    }

    fn remove_names(&self, id: u64, start: usize, symbols: &[Symbol]) {
        for (i, chunk) in symbols.chunks(NAME_BATCH).enumerate() {
            self.write().remove_names(id, start + i * NAME_BATCH, chunk);
        }
    }

    pub fn forget_file(&self, path: &Path) {
        self.forget_files([path]);
    }

    pub fn forget_files<'a>(&self, paths: impl IntoIterator<Item = &'a Path>) {
        self.replace_files(None, paths, []);
    }

    pub fn files_in(&self, dir: &Path) -> Vec<Arc<Path>> {
        let mut found = Vec::new();
        self.visit_files(|path, _, _, _| {
            if path.starts_with(dir) {
                found.push(Arc::clone(path));
            }
        });
        found
    }

    /// The watcher may report only the directory when a whole subtree moves or disappears.
    pub fn forget_under(&self, dirs: &[PathBuf]) {
        if dirs.is_empty() {
            return;
        }
        let gone: FxHashSet<&Path> = dirs.iter().map(PathBuf::as_path).collect();
        let mut under = Vec::new();
        self.visit_files(|path, _, _, _| {
            if path.ancestors().skip(1).any(|dir| gone.contains(dir)) {
                under.push(Arc::clone(path));
            }
        });
        self.forget_files(under.iter().map(AsRef::as_ref));
    }

    fn needs_refresh(&self, b: &Buffer, origin: BufferId) -> bool {
        if !loaded(b) {
            return false;
        }
        let entries = self.read();
        if let Some(entry) = entries.buffers.get(&b.id) {
            return b.id == origin || b.version() != entry.version || b.major != entry.major;
        }
        if b.file.is_none() {
            return b.id == origin;
        }
        // A large visit may have skipped automatic extraction and have no disk entry.
        drop(entries);
        self.disk_outline(b).is_none()
    }
}

/// Match the prefix case-sensitively and apply the limit in name order.
pub fn lookup(index: &SymbolIndex, prefix: &str, limit: usize) -> Vec<Symbol> {
    lookup_in(index, prefix, limit, None, |_| None)
}

/// [`lookup`] filtered by `language` before applying `limit`. `None` takes every language.
pub fn lookup_in(
    index: &SymbolIndex,
    prefix: &str,
    limit: usize,
    language: Option<LanguageId>,
    buffer_language: impl Fn(BufferId) -> Option<LanguageId>,
) -> Vec<Symbol> {
    index.find_names(prefix, false, limit, language, buffer_language)
}

pub trait SymbolFeeder {
    fn name(&self) -> &str;

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool;

    /// Return the version the positions refer to, even if the buffer has changed since.
    fn symbols(
        &self,
        core: &AsyncCx,
        buffer: BufferId,
        cancel: CancelToken,
    ) -> LocalBoxFuture<'static, Result<(Version, Vec<Symbol>), CmdError>>;
}

#[derive(Default)]
struct Feeders(Vec<(UnitId, Rc<dyn SymbolFeeder>)>);

/// Only the first applicable feeder gets a request, even if it fails.
fn feeder_for(ed: &Editor, buffer: BufferId) -> Option<Rc<dyn SymbolFeeder>> {
    let feeders = ed.ext.get::<Feeders>()?;
    feeders
        .0
        .iter()
        .filter(|(unit, _)| ed.units.is_open(*unit))
        .map(|(_, feeder)| feeder)
        .find(|feeder| feeder.applies(ed, buffer))
        .cloned()
}

pub fn define_feeder(reg: &mut Registrar<'_>, feeder: Rc<dyn SymbolFeeder>) -> Result<(), RegisterError> {
    let name: Arc<str> = Arc::from(feeder.name());
    let unit = reg.unit();
    let ed = reg.editor();
    let feeders = ed.ext.get_or_default::<Feeders>();
    if feeders.0.iter().any(|(_, f)| f.name() == &*name) {
        return Err(RegisterError::Duplicate {
            what: "symbol feeder",
            name,
        });
    }
    feeders.0.push((unit, feeder));
    ed.units.record(
        unit,
        Box::new(move |cx| {
            if let Some(feeders) = cx.editor().ext.get_mut::<Feeders>() {
                feeders
                    .0
                    .retain(|(owner, f)| *owner != unit || f.name() != &*name);
            }
        }),
    );
    Ok(())
}

/// If the feeder fails, fall back to a fresh tags query unless cancelled.
pub async fn refresh(core: &AsyncCx, buffer: BufferId) -> Result<Arc<[Symbol]>, CmdError> {
    refresh_buffer(core, buffer, true).await
}

async fn refresh_buffer(
    core: &AsyncCx,
    buffer: BufferId,
    ask_feeder: bool,
) -> Result<Arc<[Symbol]>, CmdError> {
    let found = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let b = ed.buffers.get(buffer)?;
        let path: Option<Arc<Path>> = b.file.as_ref().map(|f| Arc::from(f.path.as_path()));
        let tagged = state::state(ed, buffer).is_some();
        Some((
            SymbolIndex::of(ed),
            b.version(),
            b.major,
            path,
            clean_stamp(b),
            ask_feeder.then(|| feeder_for(ed, buffer)).flatten(),
            tagged,
        ))
    })?;
    let (index, version, major, path, clean, feeder, tagged) =
        found.ok_or_else(|| CmdError::user("No such buffer"))?;
    if (feeder.is_some() || !ask_feeder)
        && let Some(symbols) = index.current(buffer, version, major, SymbolSource::Lsp)
    {
        return Ok(symbols);
    }
    let id = index.begin_buffer(buffer, path.as_deref(), clean);
    let cancel = core
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel);
    if let Some(feeder) = feeder {
        match feeder.symbols(core, buffer, cancel.clone()).await {
            Ok((at, symbols)) => {
                let (symbols, aliases) = if tagged {
                    with_unlisted_tags(core, buffer, at, symbols, cancel.clone()).await?
                } else {
                    (symbols, Vec::new())
                };
                let entry = Stored {
                    id,
                    major,
                    version: at,
                    path,
                    source: SymbolSource::Lsp,
                    aliases,
                };
                return store(core, index, buffer, entry, cancel, move || Arc::from(symbols)).await;
            }
            Err(CmdError::Cancelled) => return Err(CmdError::Cancelled),
            Err(err) => tracing::debug!(target: "ned_complete", "{} symbols: {err}", feeder.name()),
        }
    }
    if !tagged {
        index.discard_outline(buffer, id);
        return Ok(Arc::from(Vec::new()));
    }
    if let Some(symbols) = index.current(buffer, version, major, SymbolSource::Tags) {
        return Ok(symbols);
    }
    let tags = state::tags(core, buffer).await?;
    let symbols = move || {
        tags.iter()
            .map(|tag| Symbol::of_tag(buffer, tag))
            .collect::<Arc<[_]>>()
    };
    // A grammar can finish building without a text change. Caching an empty result would hide its tags.
    let parsed = core.read(|r| state::state(r.editor(), buffer).is_some_and(|s| s.parsed().is_some()))?;
    if !parsed {
        index.discard_outline(buffer, id);
        return Ok(core
            .services()
            .cpu
            .run(Prio::Interactive, cancel, move |_| symbols())
            .await?);
    }
    let entry = Stored {
        id,
        major,
        version,
        path,
        source: SymbolSource::Tags,
        aliases: Vec::new(),
    };
    store(core, index, buffer, entry, cancel, symbols).await
}

/// clangd omits local classes and their members. Only add tags from the version the server saw.
async fn with_unlisted_tags(
    core: &AsyncCx,
    buffer: BufferId,
    version: Version,
    symbols: Vec<Symbol>,
    cancel: CancelToken,
) -> Result<(Vec<Symbol>, Vec<Symbol>), CmdError> {
    let tags = match state::tags(core, buffer).await {
        Ok(tags) => tags,
        Err(CmdError::Cancelled) => return Err(CmdError::Cancelled),
        Err(err) => {
            tracing::debug!(target: "ned_complete", "the tags beside the server's symbols: {err}");
            return Ok((symbols, Vec::new()));
        }
    };
    let text = core.read(|r| {
        let b = r.editor().buffers.get(buffer)?;
        (b.version() == version).then(|| b.text().clone())
    })?;
    let Some(text) = text else {
        return Ok((symbols, Vec::new()));
    };
    let pool = core.services().cpu.clone();
    Ok(pool
        .run(Prio::Interactive, cancel, move |_| {
            merge_tags(&text, buffer, symbols, &tags)
        })
        .await?)
}

/// A server name can include a tag on its line (`Foo::bar`, `impl Display for Foo`, `Pair<int>`).
/// List it once, but keep the tag for jumps to its exact name. Leave defuns to the server.
fn merge_tags(
    text: &Text,
    buffer: BufferId,
    mut symbols: Vec<Symbol>,
    tags: &[Tag],
) -> (Vec<Symbol>, Vec<Symbol>) {
    let mut by_line = FxHashMap::<u32, SmallVec<[(&str, Pos); 2]>>::default();
    for symbol in &symbols {
        if let SymbolAt::Buffer { pos, .. } = symbol.at {
            by_line
                .entry(text.line_of(pos.min(text.len())))
                .or_default()
                .push((&symbol.name, pos));
        }
    }
    let mut unlisted = Vec::new();
    let mut aliases = Vec::new();
    'tags: for tag in tags.iter().filter(|tag| &*tag.kind != state::DEFUN_KIND) {
        let line = text.line_of(tag.name_range.start.min(text.len()));
        let mut exact = false;
        let mut qualified = false;
        for &(name, pos) in by_line.get(&line).into_iter().flatten() {
            if name == tag.name.as_ref() {
                // A different definition on this line can have the same short name.
                if tag.name_range.contains(&pos) {
                    continue 'tags;
                }
                exact = true;
            } else if name
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|part| part == tag.name.as_ref())
            {
                qualified = true;
            }
        }
        if qualified {
            aliases.push(Symbol::of_tag(buffer, tag));
        } else if !exact {
            unlisted.push(Symbol::of_tag(buffer, tag));
        }
    }
    drop(by_line);
    if !unlisted.is_empty() {
        symbols.extend(unlisted);
        symbols.sort_by_key(|s| match s.at {
            SymbolAt::Buffer { pos, .. } | SymbolAt::File { pos, .. } => pos,
        });
    }
    (symbols, aliases)
}

struct Stored {
    id: u64,
    major: ModeId,
    version: Version,
    path: Option<Arc<Path>>,
    source: SymbolSource,
    aliases: Vec<Symbol>,
}

/// Stages all names off-core. Validates the text, mode and path on the core immediately
/// before the swap, so a late outline cannot resurrect a killed or edited buffer.
async fn store(
    core: &AsyncCx,
    index: SymbolIndex,
    buffer: BufferId,
    entry: Stored,
    cancel: CancelToken,
    symbols: impl FnOnce() -> Arc<[Symbol]> + Send + 'static,
) -> Result<Arc<[Symbol]>, CmdError> {
    let worker = index.clone();
    let names = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel, move |_| {
            worker.stage_buffer(entry.id, symbols(), entry.aliases)
        })
        .await?;
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let b = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?;
        if b.version() != entry.version
            || b.major != entry.major
            || b.file.as_ref().map(|f| f.path.as_path()) != entry.path.as_deref()
        {
            return Err(CmdError::Cancelled);
        }
        index
            .publish_buffer(
                buffer,
                BufferEntry {
                    major: entry.major,
                    version: entry.version,
                    source: entry.source,
                    names,
                },
            )
            .ok_or(CmdError::Cancelled)
    })?
}

/// Refresh the origin and stale buffers in this lookup. A busy server can be
/// skipped while still using its current outlines and local tags.
pub async fn refresh_lookup(
    core: &AsyncCx,
    origin: BufferId,
    buffers: impl IntoIterator<Item = BufferId>,
    ask_feeder: bool,
) -> Result<(), CmdError> {
    let stale = core.update(|cx| {
        let ed = cx.editor();
        let index = SymbolIndex::of(ed);
        buffers
            .into_iter()
            .filter(|&id| {
                ed.flush(id);
                ed.buffers.get(id).is_some_and(|b| index.needs_refresh(b, origin))
            })
            .collect::<Vec<_>>()
    })?;
    let refreshed =
        futures_util::future::join_all(stale.into_iter().map(|b| refresh_buffer(core, b, ask_feeder))).await;
    for result in refreshed {
        match result {
            Ok(_) => {}
            Err(err @ (CmdError::Cancelled | CmdError::Quit)) => return Err(err),
            Err(err) => tracing::debug!(target: "ned_complete", "a symbol refresh failed: {err}"),
        }
    }
    Ok(())
}

/// Larger buffers refresh only on request.
const AUTO_LIMIT: usize = 1 << 20;

fn loaded(buffer: &Buffer) -> bool {
    !buffer.flags.contains(BufferFlags::LOADING) && !ned_core::session::restore::is_placeholder(buffer)
}

fn clean_stamp(b: &Buffer) -> Option<Stamp> {
    let stat = b.file.as_ref()?.stat.as_ref()?;
    (loaded(b) && !b.modified() && stat.mtime.is_some()).then(|| Stamp::of(stat))
}

/// `true` means another event arrived during the refresh and the buffer needs another pass.
#[derive(Default)]
struct Refreshing(FxHashMap<BufferId, bool>);

fn refresh_soon(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(buffer) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    ed.flush(buffer);
    let Some(b) = ed.buffers.get(buffer) else {
        return Ok(Value::Nil);
    };
    // A streamed file can enter its mode with only the first part loaded.
    if !loaded(b) {
        return Ok(Value::Nil);
    }
    SymbolIndex::of(ed)
        .write()
        .bind(buffer, b.file.as_ref().map(|f| f.path.as_path()), clean_stamp(b));
    if b.file.is_none() || b.text().len() > AUTO_LIMIT {
        return Ok(Value::Nil);
    }
    let refreshing = &mut ed.ext.get_or_default::<Refreshing>().0;
    if let Some(again) = refreshing.get_mut(&buffer) {
        *again = true;
        return Ok(Value::Nil);
    }
    refreshing.insert(buffer, false);
    cx.spawn(TaskScope::Detached, "symbols.refresh", move |core| {
        Box::pin(async move {
            loop {
                if let Err(err) = refresh(&core, buffer).await {
                    tracing::debug!(target: "ned_complete", "a symbol refresh failed: {err}");
                }
                let again = core.update(|cx| {
                    let refreshing = &mut cx.editor().ext.get_or_default::<Refreshing>().0;
                    match refreshing.get_mut(&buffer) {
                        Some(again) if *again => {
                            *again = false;
                            true
                        }
                        _ => {
                            refreshing.remove(&buffer);
                            false
                        }
                    }
                });
                if !matches!(again, Ok(true)) {
                    break;
                }
            }
        })
    });
    Ok(Value::Nil)
}

fn killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(buffer) = args.first().and_then(Value::as_buffer) {
        SymbolIndex::of(cx.editor()).forget_buffer(buffer);
    }
    Ok(Value::Nil)
}

pub const MAX_USES: usize = 10_000;

fn escaped(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        if r"\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[derive(Debug)]
pub struct SymbolUse {
    pub path: Arc<Path>,
    /// Its one-based line number.
    pub line_number: u64,
    /// The excerpt with one character of word context on either side.
    pub line: Vec<u8>,
    /// The byte column where `line` starts, including the context.
    pub offset: usize,
    /// The visible bytes of `line`.
    pub shown: Range<usize>,
}

fn whole_chars(line: &[u8], mut range: Range<usize>) -> Range<usize> {
    while range.start > 0 && line[range.start] & 0xc0 == 0x80 {
        range.start -= 1;
    }
    while range.end < line.len() && line[range.end] & 0xc0 == 0x80 {
        range.end += 1;
    }
    range
}

fn word_context(line: &[u8], shown: &Range<usize>) -> Range<usize> {
    whole_chars(
        line,
        shown.start.saturating_sub(1)..(shown.end + 1).min(line.len()),
    )
}

impl SymbolUse {
    fn from_hit(hit: GrepHit, symbol: &WholeSymbol) -> Self {
        let GrepHit {
            path,
            line_number,
            line,
            ..
        } = hit;
        const LIMIT: usize = 1_000;
        let (offset, shown, line) = if line.len() > LIMIT {
            let first = symbol.first_span(&line).unwrap_or_default();
            let start = first.start.saturating_sub(LIMIT / 4);
            let end = (start + LIMIT).max(first.end).min(line.len());
            let shown = whole_chars(&line, start..end);
            let context = word_context(&line, &shown);
            let offset = context.start;
            (
                offset,
                shown.start - offset..shown.end - offset,
                line[context].to_vec(),
            )
        } else {
            (0, 0..line.len(), line)
        };
        Self {
            path,
            line_number,
            line,
            offset,
            shown,
        }
    }
}

#[derive(Debug, Default)]
pub struct Uses {
    /// The first `MAX_USES` hits in file and line order.
    pub hits: Vec<SymbolUse>,
    pub capped: bool,
    /// Why some files could not be searched. The hits are still usable.
    pub incomplete: Option<String>,
}

struct ByPlace(SymbolUse);

impl ByPlace {
    fn key(&self) -> (&Path, u64) {
        (&self.0.path, self.0.line_number)
    }
}

impl PartialEq for ByPlace {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for ByPlace {}

impl PartialOrd for ByPlace {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ByPlace {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key().cmp(&other.key())
    }
}

/// Keep the first hits in file order regardless of the parallel walk's delivery order.
#[derive(Default)]
struct FirstUses {
    kept: BinaryHeap<ByPlace>,
    capped: bool,
}

impl FirstUses {
    fn add(&mut self, hit: SymbolUse, limit: usize) {
        let hit = ByPlace(hit);
        if self.kept.len() < limit {
            self.kept.push(hit);
            return;
        }
        self.capped = true;
        if self.kept.peek().is_some_and(|last| hit < *last) {
            self.kept.pop();
            self.kept.push(hit);
        }
    }

    fn into_uses(self) -> Uses {
        Uses {
            hits: self.kept.into_sorted_vec().into_iter().map(|h| h.0).collect(),
            capped: self.capped,
            incomplete: None,
        }
    }
}

/// Symbol boundaries depend on the language. In Lisp, `set-name` must skip `set-name-hook`.
#[derive(Clone, Debug)]
pub struct WholeSymbol {
    /// Remote rg finds literal lines. The same matcher checks their boundaries here.
    name: Arc<str>,
    query: GrepQuery,
    /// The same pattern, for the first match alone: a long line's excerpt needs no other.
    first: Matcher,
}

impl WholeSymbol {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn new(name: &str, extra: &str) -> Result<WholeSymbol, CmdError> {
        let part = format!(r"[\p{{L}}\p{{N}}\p{{M}}{}]", escaped(extra));
        let pattern = format!("(?<!{part}){}(?!{part})", escaped(name));
        let query = GrepQuery::new(&[pattern.as_str()], &uses_options())
            .map_err(|e| CmdError::user(e.to_string()))?;
        let first = Pattern::compile(&pattern, Syntax::Pcre, CaseMode::Exact, Context::Grep)
            .and_then(|p| p.matcher())
            .map_err(|e| CmdError::user(e.to_string()))?;
        Ok(WholeSymbol {
            name: Arc::from(name),
            query,
            first,
        })
    }

    fn first_span(&self, line: &[u8]) -> Option<Range<usize>> {
        self.first.find_at(line, 0).ok().flatten()
    }

    pub fn spans(&self, line: &[u8]) -> Vec<Range<usize>> {
        self.query.highlight(line)
    }

    /// Whole matches inside an excerpt, in the original line's byte columns.
    /// The boundary tests need one character beyond each cut.
    pub fn spans_in(&self, line: &[u8], shown: Range<usize>) -> Vec<Range<usize>> {
        if shown == (0..line.len()) {
            return self.spans(line);
        }
        if shown.is_empty() || shown.end > line.len() {
            return Vec::new();
        }
        let context = word_context(line, &shown);
        let start = context.start;
        let mut spans = self.spans(&line[context]);
        spans.retain_mut(|span| {
            span.start += start;
            span.end += start;
            shown.start <= span.start && span.end <= shown.end
        });
        spans
    }
}

fn uses_options() -> GrepOptions {
    GrepOptions {
        case: CaseMode::Exact,
        // Keep the match until SymbolUse can take a bounded excerpt around it.
        max_columns: None,
        ..GrepOptions::default()
    }
}

/// The files of a reference lookup. Take the texts before the first summary read so
/// the definition rows and the later search use the same lines.
pub struct UseFiles {
    roots: Vec<PathBuf>,
    visited: FxHashMap<PathBuf, (BufferId, Version, Text)>,
}

impl UseFiles {
    pub fn snapshot(ed: &mut Editor, roots: Vec<PathBuf>) -> Self {
        let inside = |path: &Path| roots.iter().any(|root| path.starts_with(root));
        let files: Vec<_> = ed
            .buffers
            .iter()
            .filter_map(|(id, b)| {
                let file = b.file.as_ref()?;
                if !loaded(b) {
                    return None;
                }
                let path = std::iter::once(&file.path)
                    .chain(file.canonical.as_ref())
                    .find(|path| inside(path))?;
                Some((id, path.clone()))
            })
            .collect();
        let mut visited = FxHashMap::default();
        for (id, path) in files {
            ed.flush(id);
            if let Some(b) = ed.buffers.get(id) {
                visited.insert(path, (id, b.version(), b.text().clone()));
            }
        }
        Self { roots, visited }
    }

    pub fn text(&self, path: &Path) -> Option<&Text> {
        self.visited.get(path).map(|(_, _, text)| text)
    }

    pub fn original(&self, path: &Path) -> Option<(BufferId, Version, Text)> {
        self.visited.get(path).cloned()
    }

    /// The local walker applies ignore rules before substituting a buffer for its file.
    /// A remote job cannot see buffer edits, so search those snapshots here as well.
    fn search(
        &self,
        symbol: &WholeSymbol,
        budget: &ned_base::CpuBudget,
        cancel: &CancelToken,
        found: &Mutex<FirstUses>,
    ) -> Result<(), WalkError> {
        let out = |batch: GrepBatch| {
            let hits: Vec<_> = batch
                .hits
                .into_iter()
                .map(|hit| SymbolUse::from_hit(hit, symbol))
                .collect();
            let mut found = crate::lock(found);
            for hit in hits {
                found.add(hit, MAX_USES);
            }
        };
        let options = uses_options();
        let mut local = Vec::new();
        for (path, (_, _, text)) in &self.visited {
            if is_remote(path) {
                ned_search::grep::grep_text(path, &symbol.query, &options, text, cancel, &out)?;
            } else {
                local.push((path.clone(), text.clone()));
            }
        }
        let roots: Vec<_> = self
            .roots
            .iter()
            .map(PathBuf::as_path)
            .filter(|p| !is_remote(p))
            .collect();
        ned_search::grep::grep_with_unsaved(
            &roots,
            &symbol.query,
            &options,
            &local,
            Some(budget),
            cancel,
            &out,
        )
    }
}

pub async fn symbol_uses(
    core: &AsyncCx,
    files: &Arc<UseFiles>,
    symbol: &WholeSymbol,
    cancel: &CancelToken,
) -> Result<Uses, CmdError> {
    let pool = core.services().cpu.clone();
    let budget = pool.budget();
    let found = Arc::new(Mutex::new(FirstUses::default()));
    let mut notes = Vec::new();
    let local = {
        let (files, symbol, found) = (files.clone(), symbol.clone(), found.clone());
        pool.run(Prio::Interactive, cancel.clone(), move |tok| {
            files.search(&symbol, &budget, tok, &found)
        })
        .await?
    };
    match local {
        Ok(()) => {}
        Err(err @ WalkError::Incomplete { .. }) => notes.push(err.to_string()),
        Err(WalkError::Cancelled) => return Err(CmdError::Cancelled),
        Err(err) => return Err(CmdError::user(err.to_string())),
    }
    for root in &files.roots {
        // Linked files are already covered by their buffers.
        if !is_remote(root) || files.visited.contains_key(root) {
            continue;
        }
        cancel.check()?;
        let (snapshots, whole, kept) = (files.clone(), symbol.clone(), found.clone());
        let error = crate::pickers::external::symbol_lines(core, root, &symbol.name, cancel, move |hit| {
            if snapshots.text(&hit.path).is_none() && whole.first_span(&hit.line).is_some() {
                crate::lock(&kept).add(SymbolUse::from_hit(hit, &whole), MAX_USES);
            }
        })
        .await?;
        if let Some(error) = error {
            notes.push(format!("{}: {error}", root.display()));
        }
    }
    let mut uses = pool
        .run(Prio::Interactive, cancel.clone(), move |_| {
            std::mem::take(&mut *crate::lock(&found)).into_uses()
        })
        .await?;
    if !notes.is_empty() {
        let note = notes.join("\n");
        core.update(|cx| cx.editor().messages.push(note.clone()))?;
        uses.incomplete = Some(note);
    }
    Ok(uses)
}

fn hook(
    reg: &Registrar<'_>,
    kind: EventKind,
    f: fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>,
) -> Subscription {
    Subscription {
        id: Default::default(),
        kind,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(f)),
        owner: reg.unit(),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.editor().ext.insert(SymbolIndex::default());
    for kind in [
        EventKind::Feature(Arc::from(VISITED)),
        EventKind::Feature(Arc::from(RENAMED)),
        EventKind::BufferSaved,
        EventKind::BufferModeChanged,
    ] {
        let sub = hook(reg, kind, refresh_soon);
        reg.on(sub);
    }
    let sub = hook(reg, EventKind::BufferKilled, killed);
    reg.on(sub);
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::single_range_in_vec_init,
    reason = "the tests compare the one match of a line"
)]
mod tests {
    use super::*;

    fn buffer(n: u32) -> BufferId {
        BufferId::from(slotmap::KeyData::from_ffi(u64::from(n) | (1 << 32)))
    }

    fn symbol(name: &str, at: SymbolAt, source: SymbolSource) -> Symbol {
        Symbol {
            name: Arc::from(name),
            kind: Arc::from("function"),
            container: Arc::from(Vec::new()),
            at,
            source,
        }
    }

    fn in_buffer(name: &str, buffer: BufferId, pos: Pos) -> Symbol {
        symbol(name, SymbolAt::Buffer { buffer, pos }, SymbolSource::Tags)
    }

    fn in_file(name: &str, path: &Arc<Path>, pos: Pos) -> Symbol {
        let at = SymbolAt::File {
            path: Arc::clone(path),
            pos,
        };
        symbol(name, at, SymbolSource::Indexed)
    }

    #[test]
    fn exact_lookup_drops_a_batch_replaced_during_the_scan() {
        let index = SymbolIndex::default();
        let b = buffer(1);
        let publish = |n| {
            index.set_buffer(
                b,
                Version::ZERO,
                ModeId(1),
                None,
                SymbolSource::Tags,
                (0..n).map(|pos| in_buffer("x", b, pos)).collect(),
            )
        };
        publish(NAME_BATCH);
        let replaced = std::cell::Cell::new(false);
        let lang = LanguageId(1);
        let hits = index.find_names("x", true, usize::MAX, Some(lang), |_| {
            if !replaced.replace(true) {
                publish(2);
            }
            Some(lang)
        });
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn a_late_staged_outline_cannot_replace_a_newer_generation() {
        let index = SymbolIndex::default();
        let b = buffer(1);
        let id = index.write().allocate();
        let names = index.stage_buffer(id, Arc::from([in_buffer("late", b, 0)]), Vec::new());
        assert!(index.definitions("late").is_empty());
        index.set_buffer(
            b,
            Version::ZERO,
            ModeId(1),
            None,
            SymbolSource::Lsp,
            Arc::from([in_buffer("new", b, 0)]),
        );
        let late = BufferEntry {
            major: ModeId(1),
            version: Version::ZERO,
            source: SymbolSource::Lsp,
            names,
        };
        assert!(index.publish_buffer(b, late).is_none());
        assert_eq!(index.definitions("new").len(), 1);
        index.forget_buffer(b);
        assert!(lookup(&index, "", 10).is_empty());
        ned_base::reaper::barrier();
        assert!(index.read().names.is_empty());
    }

    #[test]
    fn a_visiting_buffer_stands_for_its_indexed_file() {
        let index = SymbolIndex::default();
        let language = LanguageId(3);
        let path: Arc<Path> = Arc::from(Path::new("/p/src/a.rs"));
        let other: Arc<Path> = Arc::from(Path::new("/p/src/b.rs"));
        index.set_file(
            Arc::clone(&path),
            language,
            Arc::from([in_file("alpha", &path, 3)]),
        );
        index.set_file(
            Arc::clone(&other),
            language,
            Arc::from([in_file("alpha", &other, 7)]),
        );
        assert_eq!(index.definitions("alpha").len(), 2);
        assert_eq!(index.files_matching(language, |p| p.starts_with("/p")).len(), 2);
        let b = buffer(2);
        let mine = Arc::from([in_buffer("alpha", b, 3)]);
        index.set_buffer(
            b,
            Version::ZERO,
            ModeId(1),
            Some(Arc::clone(&path)),
            SymbolSource::Tags,
            mine,
        );
        let found = index.definitions("alpha");
        assert_eq!(found.len(), 2);
        assert!(matches!(found[0].at, SymbolAt::Buffer { .. }), "buffers first");
        assert_eq!(found[1].path(), Some(&other));
        index.write().bind(b, Some(&other), None);
        assert_eq!(index.definitions("alpha")[1].path(), Some(&path));
        assert_eq!(index.files_matching(language, |p| p.starts_with("/p")).len(), 1);
        index.forget_buffer(b);
        assert_eq!(index.definitions("alpha").len(), 2, "the file is listed again");
        index.set_file(Arc::clone(&path), language, Arc::from(Vec::new()));
        index.forget_file(&other);
        assert!(index.definitions("alpha").is_empty());
        assert_eq!(index.file_count(), 1);
        assert!(index.has_file(&path));
        assert!(index.files_matching(language, |p| p.starts_with("/q")).is_empty());
    }

    #[test]
    fn file_publication_releases_the_index_between_files() {
        let index = SymbolIndex::default();
        let files = (0..256).map(|n| {
            assert!(
                index.state.try_read().is_some(),
                "reader blocked while fetching next file"
            );
            let path: Arc<Path> = Arc::from(Path::new(&format!("/p/{n}.rs")));
            let symbols: Arc<[Symbol]> = Arc::from([in_file("new", &path, 7)]);
            (path, LanguageId(1), symbols)
        });
        index.set_files(files);
        assert_eq!(index.definitions("new").len(), 256);
    }

    fn hit(path: &str, line: u64) -> SymbolUse {
        SymbolUse {
            path: Arc::from(Path::new(path)),
            line_number: line,
            line: Vec::new(),
            offset: 0,
            shown: 0..0,
        }
    }

    #[test]
    fn the_uses_kept_are_the_first_in_file_and_line_order_whatever_order_they_come_in() {
        let places = [("/p/c", 1), ("/p/a", 9), ("/p/b", 2), ("/p/a", 3), ("/p/d", 1)];
        let kept = |order: &[usize]| {
            let mut found = FirstUses::default();
            for &i in order {
                let (path, line) = places[i];
                found.add(hit(path, line), 3);
            }
            let uses = found.into_uses();
            let at: Vec<(String, u64)> = uses
                .hits
                .iter()
                .map(|h| (h.path.display().to_string(), h.line_number))
                .collect();
            (at, uses.capped)
        };
        let want = vec![
            ("/p/a".to_owned(), 3),
            ("/p/a".to_owned(), 9),
            ("/p/b".to_owned(), 2),
        ];
        assert_eq!(kept(&[0, 1, 2, 3, 4]), (want.clone(), true));
        assert_eq!(kept(&[4, 3, 2, 1, 0]), (want.clone(), true));
        assert_eq!(kept(&[2, 4, 0, 3, 1]), (want, true));
        let (all, capped) = kept(&[1, 3]);
        assert_eq!(all.len(), 2);
        assert!(!capped);
    }

    fn spans(name: &str, extra: &str, line: &str) -> Vec<Range<usize>> {
        WholeSymbol::new(name, extra)
            .expect("a pattern")
            .spans(line.as_bytes())
    }

    const LISP: &str = "!$%&*+-./:<=>?@^_{|}~";

    #[test]
    fn an_unavailable_ssh_job_reports_an_incomplete_search_and_keeps_live_hits() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let root = PathBuf::from("/ssh:host:/repo");
        let path = root.join("main.el");
        let files = Arc::new(UseFiles {
            roots: vec![root],
            visited: [(
                path.clone(),
                (
                    buffer(1),
                    Version::ZERO,
                    Text::from("(set-name-hook)\n(set-name t)\n(SET-NAME nil)\n"),
                ),
            )]
            .into_iter()
            .collect(),
        });
        let uses = h
            .run("test.symbol_uses", move |core| async move {
                let symbol = WholeSymbol::new("set-name", LISP)?;
                symbol_uses(&core, &files, &symbol, &CancelToken::never()).await
            })
            .expect("search finishes")
            .expect("partial results");
        let reason = uses.incomplete.expect("the harness has no jobs");
        assert!(
            reason.contains("/ssh:host:/repo") && reason.contains("rg:"),
            "{reason}"
        );
        assert_eq!(uses.hits.len(), 1);
        assert_eq!(uses.hits[0].path.as_ref(), path.as_path());
        assert_eq!(uses.hits[0].line_number, 2);
    }

    #[test]
    fn cropping_a_reference_keeps_both_word_boundaries_and_the_original_column() {
        let symbol = WholeSymbol::new("foo", "_").unwrap();
        for edge in ["x", "界"] {
            let hit = GrepHit {
                path: Arc::from(Path::new("/p/a.rs")),
                line_number: 1,
                line: format!("// {edge}foo{}foo{}foo{edge}", " ".repeat(247), " ".repeat(744)).into_bytes(),
                omitted: false,
                omitted_match: None,
            };
            let found = SymbolUse::from_hit(hit, &symbol);
            assert_eq!(found.shown, edge.len()..edge.len() + 1000);
            assert_eq!(found.line.len(), 1000 + 2 * edge.len());
            let matches = symbol.spans_in(&found.line, found.shown);
            assert_eq!(matches.len(), 1);
            assert_eq!(found.offset + matches[0].start, 253 + edge.len());
        }
    }

    #[test]
    fn symbol_matches_use_literal_names_and_the_languages_word_boundaries() {
        let lisp_name = "adh--apply-flycheck";
        for (name, extra, line, hit) in [
            (lisp_name, LISP, "(adh--apply-flycheck t)", 1..20),
            (lisp_name, LISP, "#'adh--apply-flycheck)", 2..21),
            ("foo_bar", "_", "x = foo_bar(1) - foo_bar2;", 4..11),
            ("foo_bar", "_", "my_foo_bar-foo_bar", 11..18),
            ("helper", "_", "let helper_count = helper();", 19..25),
            ("größe", "_", "größe + größen", 0..7),
            ("*scratch*", LISP, r#"(get-buffer "*scratch*")"#, 13..22),
            ("a.b", LISP, "(a.b axb)", 1..4),
            ("a$b", LISP, "(a$b)", 1..4),
            ("1+", LISP, "(1+ x) (1+x)", 1..3),
            ("--var-name", "-_", "color: var(--var-name); --var-name-2", 11..21),
        ] {
            assert_eq!(spans(name, extra, line), [hit], "{line}");
        }
        for line in [
            "(adh--apply-flycheck-x t)",
            "my-adh--apply-flycheck",
            "(adh--apply t)",
        ] {
            assert!(spans(lisp_name, LISP, line).is_empty(), "{line}");
        }
        assert_eq!(
            spans(lisp_name, LISP, "adh--apply-flycheck adh--apply-flycheck"),
            [0..19, 20..39]
        );
    }
}
