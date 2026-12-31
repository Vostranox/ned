// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Per-buffer syntax state. Trees and their overrides stay in the coordinates they were parsed
//! in. Each tree and running job has a composed change to the latest synced text. Structure
//! commands use only the whole-file tree. Chunks paint within their trusted ranges.

use std::cell::{Cell, OnceCell};
use std::mem;
use std::ops::{ControlFlow, Range};
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use futures_util::future::{Either, LocalBoxFuture, select};
use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, Deferred, LanguageId, ModeId, Pos, Version, ViewId};
use ned_lang::indent::IndentSpec;
use ned_lang::indent::preproc::{CodeView, FOREGROUND_BYTES};
use ned_lang::parse::ParseMode;
use ned_lang::query::QueryKind;
use ned_lang::syntax::lang::{LangSyntax, SyntaxDef};
use ned_lang::syntax::overrides::OverrideKind;
use ned_lang::syntax::ppss::Followed;
use ned_lang::syntax::table::SyntaxTable;
use ned_lang::syntax::{Overrides, PpssCache, Syntax};
use ned_lang::thing::index::ThingIndex;
use ned_lang::thing::{CompiledStructure, Thing};
use ned_lang::{InjectionResolver, LanguageDef, Parsed, QuerySet, SyntaxTree};
use ned_text::{ChangeSet, Text, TxMap};
use tree_sitter::{CaptureQuantifier, QueryCursor};

use super::chunks::{ChunkTree, Failure, InFlight};
use super::composed::{self, Composed, Step};
use super::decorator::FaceTable;
use super::fontify::Fontification;
use super::languages::Prepared;
use crate::command::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::option::editing::{INDENT_TABS, TAB_WIDTH};
use crate::option::{Auto, OptType};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::task::TaskScope;

crate::declare_options! {
    /// The indentation step in columns (EditorConfig's `indent_size`). A language's mode sets its own.
    pub INDENT_WIDTH: u32 = "indent.width", default 4, scopes GLOBAL | MODE | BUFFER, flags SAFE,
        type OptType::Int { min: 1, max: 64 };
    /// The largest text in bytes that gets a whole-file tree, what structure commands, things, indentation
    /// and folds use. `auto` builds the tree while its estimate, the text's size times what its language's
    /// tree takes a byte (`[fontify] tree_bytes_per_byte`, the most measured: 31 for C++,
    /// 36 for Rust, 38 for C, 51 for JSON, 65 for a language that measured nothing), stays under a third
    /// of the machine's physical memory: on 32 GiB a C++ file of about 365 MB, a Rust file of about 315
    /// MB, a C file of about 300 MB, a JSON file of about 225 MB. For text averaging over 64 KiB per
    /// line, the estimated tree budget is capped at 128 MiB. A number sets the size itself; 0 gives
    /// no text a tree. Above it, chunk trees and the syntax table colour what the windows show, at any
    /// size, and the syntax table moves by the text. The tree is built at background priority behind the
    /// chunks, whatever its size; a text past half the limit lets its old tree go before a full reparse
    /// builds the next, so the two never live together; a change applies at the next edit or visit.
    pub WHOLE_TREE_MAX_BYTES: Auto<u64> = "syntax.whole_tree_max_bytes", default Auto::Auto,
        scopes GLOBAL | MODE | BUFFER, flags SAFE, unit Bytes, example Auto::Value(200 * 1024 * 1024);
}

const AUTO_SHARE: u64 = 3;

/// Fallback limit on input bytes when the platform cannot report physical memory.
const AUTO_UNKNOWN: usize = 40 * 1024 * 1024;

/// Minified JSON can need 50 bytes of tree per input byte.
const LONG_LINE_TREE_BUDGET: u64 = 128 * 1024 * 1024;

/// The automatic memory budget for parsing an unvisited file. Before decoding,
/// use zero for the unknown line length and recheck it on the decoded text.
pub fn auto_tree_max(ratio: f64, bytes_per_line: usize) -> usize {
    whole_tree_max(Auto::Auto, ratio, physical_memory(), bytes_per_line)
}

pub(crate) fn whole_tree_max(
    limit: Auto<u64>,
    ratio: f64,
    physical: Option<u64>,
    bytes_per_line: usize,
) -> usize {
    if let Auto::Value(bytes) = limit {
        return usize::try_from(bytes)
            .unwrap_or(usize::MAX)
            .min(ned_lang::parse::MAX_TREE_BYTES);
    }
    let bytes_for = |budget: u64| (budget as f64 / ratio.max(1.0)) as usize;
    let max = physical
        .map_or(AUTO_UNKNOWN, |ram| bytes_for(ram / AUTO_SHARE))
        .min(ned_lang::parse::MAX_TREE_BYTES);
    if bytes_per_line > ned_layout::cache::LONG_LINE {
        max.min(bytes_for(LONG_LINE_TREE_BUDGET))
    } else {
        max
    }
}

pub(crate) fn physical_memory() -> Option<u64> {
    static PHYSICAL: LazyLock<Option<u64>> = LazyLock::new(ned_platform::mem::physical);
    *PHYSICAL
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub name: Arc<str>,
    /// The `@definition` capture suffix, or [`DEFUN_KIND`] without a tags query.
    pub kind: Arc<str>,
    pub range: Range<Pos>,
    pub name_range: Range<Pos>,
    /// The enclosing definitions' names, outermost first (`impl Foo` › `fn bar`).
    pub path: Arc<[Arc<str>]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Blocked {
    NoGrammar,
    /// The whole-file limit still allows chunks and syntax-table highlighting.
    TooLarge,
    Failed(Arc<str>),
}

pub const DEFUN_KIND: &str = "defun";

/// The most chunk trees a buffer keeps (about 0.6 MB each at 17× their window).
pub const MAX_CHUNKS: usize = 8;

/// Replaying a large paste can cost a full parse, and composing it copies the insertion on
/// the core for every tree and job.
const MAX_JOB_INSERTED: usize = 16 * 1024 * 1024;

/// Reparsing a chunk is cheaper than copying a large insertion on the core.
const MAX_CHUNK_INSERTED: usize = 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Job {
    /// A job needs an editor-wide serial because a replacement state can parse the same version.
    pub(crate) serial: u64,
    /// Maps the job's text to the latest synced text.
    pub(crate) change: Composed,
    pub(crate) cancel: CancelToken,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Prediction {
    /// The last incremental parses in a ring of [`RECENT`] slots. `recorded` counts writes across wraps.
    incremental: [Duration; RECENT],
    recorded: usize,
    full_per_byte: Option<f64>,
}

/// The lower median keeps a single slow error recovery from making a buffer heavy.
const RECENT: usize = 8;

/// Bulk replacements cost about a full parse and would skew keystroke predictions.
const BULK_SHARE: f64 = 0.5;

/// Fallback for grammars without a prior, based on tree-sitter parsing C at 10–20 MB/s.
const FULL_NS_PER_BYTE: f64 = 80.0;

/// Until the first incremental timing, estimate a keystroke at 1/30 of a full parse.
const INCREMENTAL_SHARE: u32 = 30;

impl Prediction {
    pub(crate) fn record(&mut self, mode: ParseMode, took: Duration, len: usize, edited: usize) {
        let bulk = edited as f64 > len as f64 * BULK_SHARE;
        let mode = if bulk { ParseMode::Full } else { mode };
        match mode {
            ParseMode::Incremental => {
                self.incremental[self.recorded % RECENT] = took;
                self.recorded += 1;
            }
            ParseMode::Full => {
                let per_byte = took.as_secs_f64() * 1e9 / len.max(1) as f64;
                self.full_per_byte = Some(match self.full_per_byte {
                    Some(old) => (old + per_byte) / 2.0,
                    None => per_byte,
                });
            }
        }
    }

    /// `prior` is the grammar's full-parse cost in nanoseconds per byte.
    pub(crate) fn next(&self, incremental: bool, len: usize, prior: Option<f64>) -> Duration {
        let per_byte = self.full_per_byte.or(prior).unwrap_or(FULL_NS_PER_BYTE);
        let full = Duration::try_from_secs_f64(per_byte * len as f64 / 1e9).unwrap_or(Duration::MAX);
        if incremental {
            return self.incremental().unwrap_or(full / INCREMENTAL_SHARE);
        }
        full
    }

    fn incremental(&self) -> Option<Duration> {
        let n = self.recorded.min(RECENT);
        let mut last = self.incremental;
        let last = &mut last[..n];
        last.sort_unstable();
        last.get(n.checked_sub(1)? / 2).copied()
    }

    pub(crate) fn window(&self, len: usize, prior: Option<f64>) -> Duration {
        self.next(false, len, prior)
    }
}

#[derive(Clone, Debug)]
pub struct Painting {
    pub parsed: Parsed,
    pub change: Composed,
}

pub(crate) static NO_OVERRIDES: Overrides = Overrides::new();

pub(super) fn next_epoch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub struct SyntaxState {
    def: Arc<LanguageDef>,
    mode: ModeId,
    prepared: Option<Prepared>,
    whole: Option<Painting>,
    /// The chunk trees, oldest first.
    pub(crate) chunks: Vec<ChunkTree>,
    pub(crate) display_paints: Cell<u64>,
    /// Only the visible runs whose trees no longer fit. Valid for this text version.
    pub(crate) retained: Vec<super::chunks::Retained>,
    base: Text,
    base_version: Version,
    /// The parse job shares these overrides in the old tree's coordinates.
    overrides: Arc<Overrides>,
    /// The overrides moved into the synced text, made when asked for.
    current_overrides: OnceCell<Overrides>,
    cache: PpssCache,
    pub(crate) fontify: Fontification,
    /// Identifies a parsed tree independently of semantic highlighting and other repaints.
    tree_epoch: u64,
    things: Option<Arc<ThingIndex>>,
    things_building: Option<u64>,
    tags: Option<(Version, Arc<[Tag]>)>,
    pub(crate) job: Option<Job>,
    pub(crate) chunk_jobs: Vec<InFlight>,
    /// Retry rejected or stopped chunks only after the text or visible range changes.
    pub(crate) chunk_failures: Vec<Failure>,
    pub(crate) predict: Prediction,
    epoch: u64,
    pub(crate) blocked: Option<Blocked>,
    /// Newly prepared injections require another parse even if the tree is fresh.
    pub(crate) reparse: bool,
    /// Each provisional chunk records which injection preparations it has seen.
    pub(crate) injection_epoch: u64,
    /// Reparse when a missing grammar loads or another buffer finishes preparing an injection.
    pub(crate) awaiting: Vec<LanguageId>,
    pub(crate) faces: FaceTable,
    pub(crate) edited: Option<Instant>,
    pub(crate) wake: Option<Instant>,
    /// How many edit-chunk requests in a row cancelled an edit job before it could have landed.
    pub(crate) edit_superseded: u8,
    /// Required pause after edits repeatedly interrupt chunk parses.
    pub(crate) edit_hold: Option<Duration>,
    /// While a file loads, chunks follow appends and the whole-file parse waits.
    pub(crate) loading: bool,
    pub(crate) whole_max: usize,
}

impl Drop for SyntaxState {
    fn drop(&mut self) {
        // Pool workers may outlive the editor that requested their parses.
        if let Some(job) = &self.job {
            job.cancel.cancel();
        }
        for job in &self.chunk_jobs {
            job.cancel.cancel();
        }
        if let Some((_, cancel)) = &self.fontify.builder {
            cancel.cancel();
        }
        super::sched::reap(
            self.whole.take().map(|w| w.parsed),
            std::mem::take(&mut self.chunks),
        );
    }
}

impl std::fmt::Debug for SyntaxState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyntaxState")
            .field("language", &self.def.name)
            .field("version", &self.version())
            .field("base_version", &self.base_version)
            .field("chunks", &self.chunks.len())
            .field("job", &self.job)
            .field("blocked", &self.blocked)
            .finish_non_exhaustive()
    }
}

impl SyntaxState {
    pub(crate) fn new(def: Arc<LanguageDef>, mode: ModeId, text: &Text, version: Version) -> Self {
        let blocked = def.grammar.is_none().then_some(Blocked::NoGrammar);
        Self {
            def,
            mode,
            prepared: None,
            whole: None,
            chunks: Vec::new(),
            display_paints: Cell::new(0),
            retained: Vec::new(),
            base: text.clone(),
            base_version: version,
            overrides: Arc::new(Overrides::new()),
            current_overrides: OnceCell::new(),
            cache: PpssCache::new(),
            fontify: Fontification::default(),
            tree_epoch: 0,
            things: None,
            things_building: None,
            tags: None,
            job: None,
            chunk_jobs: Vec::new(),
            chunk_failures: Vec::new(),
            predict: Prediction::default(),
            epoch: next_epoch(),
            blocked,
            reparse: false,
            injection_epoch: 0,
            awaiting: Vec::new(),
            faces: FaceTable::default(),
            edited: None,
            wake: None,
            edit_superseded: 0,
            edit_hold: None,
            loading: false,
            whole_max: usize::MAX,
        }
    }

    pub fn language(&self) -> LanguageId {
        self.def.id
    }

    pub fn def(&self) -> &Arc<LanguageDef> {
        &self.def
    }

    pub fn mode(&self) -> ModeId {
        self.mode
    }

    /// The last whole-file tree, if a parse finished; its version may be older than the buffer's.
    pub fn tree(&self) -> Option<&SyntaxTree> {
        self.parsed().map(|parsed| &parsed.tree)
    }

    pub fn parsed(&self) -> Option<&Parsed> {
        self.whole.as_ref().map(|w| &w.parsed)
    }

    pub fn whole(&self) -> Option<&Painting> {
        self.whole.as_ref()
    }

    pub fn chunks(&self) -> &[ChunkTree] {
        &self.chunks
    }

    /// Up to two maps, oldest first, from the whole-file tree's positions to the synced text.
    /// Empty without a tree or when nothing changed.
    pub fn pending(&self) -> &[Arc<TxMap>] {
        self.whole.as_ref().map_or(&[], |whole| whole.change.maps())
    }

    pub fn prepared(&self) -> Option<&Prepared> {
        self.prepared.as_ref()
    }

    pub fn queries(&self) -> Option<&Arc<QuerySet>> {
        self.prepared.as_ref().map(|p| &p.queries)
    }

    /// The version the last whole-file tree parsed.
    pub fn version(&self) -> Option<Version> {
        self.tree().map(SyntaxTree::version)
    }

    pub fn is_fresh(&self, version: Version) -> bool {
        self.version() == Some(version)
    }

    pub fn things(&self) -> Option<&Arc<ThingIndex>> {
        self.things.as_ref()
    }

    /// Definitions cached for the synced version of the current tree.
    pub fn tags(&self) -> Option<&Arc<[Tag]>> {
        self.tags
            .as_ref()
            .filter(|(v, _)| *v == self.base_version)
            .map(|(_, tags)| tags)
    }

    /// Mapped into synced text once per catch-up, on demand.
    pub fn overrides(&self) -> &Overrides {
        match self.whole.as_ref().filter(|w| !w.change.is_identity()) {
            None => &self.overrides,
            Some(whole) => self
                .current_overrides
                .get_or_init(|| self.overrides.moved_through(whole.change.maps())),
        }
    }

    /// Overrides in the tree's original coordinates.
    pub fn tree_overrides(&self) -> &Overrides {
        &self.overrides
    }

    /// Epochs must be unique across states so redefinition triggers redisplay without a text edit.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(crate) fn repaint(&mut self) {
        self.epoch = next_epoch();
    }

    pub fn blocked(&self) -> Option<&Blocked> {
        self.blocked.as_ref()
    }

    /// The version of the newest catch-up: the changes and overrides describe this text.
    pub fn synced(&self) -> Version {
        self.base_version
    }

    pub fn synced_text(&self) -> &Text {
        &self.base
    }

    pub fn parsing(&self) -> bool {
        self.job.is_some()
    }

    pub fn fontification(&self) -> &PpssCache {
        &self.fontify.cache
    }

    pub fn predicted(&self, len: usize) -> Duration {
        self.predict
            .next(self.whole.is_some(), len, self.def.fontify.parse_ns_per_byte)
    }

    /// The whole-file size limit does not apply to chunks.
    pub fn chunks_allowed(&self) -> bool {
        self.prepared.is_some() && matches!(self.blocked, None | Some(Blocked::TooLarge))
    }
}

impl SyntaxState {
    /// Map lookups back to the tree so each keystroke need not move every override.
    pub fn syntax<'a>(&'a self, text: &'a ned_text::Text) -> ned_lang::syntax::Syntax<'a> {
        let maps = self.whole.as_ref().map_or(&[][..], |w| w.change.maps());
        Syntax::new(text, &self.def.syntax.syntax, &self.overrides, &self.cache).through(maps)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Synced {
    pub(crate) followed: Followed,
    pub(crate) synthetic: bool,
    pub(crate) given_up: Option<Parsed>,
    pub(crate) dropped: Vec<ChunkTree>,
}

impl SyntaxState {
    /// When the change log falls short, synthesize a change between the texts' common ends
    /// so retained trees can keep painting.
    pub(crate) fn sync(&mut self, text: &Text, version: Version, since: Option<ChangeSet>) -> Synced {
        let mut synced = Synced::default();
        if version == self.base_version {
            return synced;
        }
        self.retained.clear();
        let step = since.unwrap_or_else(|| {
            synced.synthetic = true;
            composed::synthetic(&self.base, text)
        });
        if let Some(first) = step.edits().first().map(|e| e.at.start) {
            let before = self.base.clone();
            let step = Step::new(&step, &before, text);
            let inserted = step.inserted();
            // Before a full reparse, drop the old tree if two trees would exceed the limit.
            let too_large = self
                .whole
                .as_ref()
                .is_some_and(|w| w.change.inserted() + inserted > MAX_JOB_INSERTED);
            if let Some(whole) = self.whole.as_mut().filter(|_| !too_large) {
                whole.change.push(&step);
            }
            let full_reparse = self.whole.as_ref().is_some_and(|w| {
                ned_lang::parse::reparses_fully(w.change.maps()) && text.len() > self.whole_max / 2
            });
            if too_large || full_reparse {
                synced.given_up = self.give_up_whole();
            }
            // Composing each append during loading would copy the new bytes into every chunk.
            let end = self.base.len();
            let appended = self.loading && step.changes().edits().iter().all(|e| e.at == (end..end));
            for mut chunk in mem::take(&mut self.chunks) {
                if appended && chunk.change.only_appends() {
                    self.chunks.extend(chunk.extended(text, version));
                } else if chunk.change.inserted() + inserted > MAX_CHUNK_INSERTED {
                    synced.dropped.push(chunk);
                } else {
                    chunk.change.push(&step);
                    self.chunks.push(chunk);
                }
            }
            self.chunk_jobs.retain_mut(|job| {
                let kept = job.change.inserted() + inserted <= MAX_CHUNK_INSERTED;
                if kept {
                    job.change.push(&step);
                } else {
                    job.cancel.cancel();
                }
                kept
            });
            if let Some(job) = self
                .job
                .take_if(|j| j.change.inserted() + inserted > MAX_JOB_INSERTED)
            {
                job.cancel.cancel();
            }
            if let Some(job) = &mut self.job {
                job.change.push(&step);
            }
            self.current_overrides = OnceCell::new();
            self.chunk_failures.clear();
            self.cache.invalidate_from(first, text.stamp());
            let syntax = Syntax::fontifying(
                text,
                &self.def.syntax.syntax,
                &NO_OVERRIDES,
                Some(&self.fontify.cache),
            );
            synced.followed = self.fontify.cache.follow(&syntax, step.changes());
        }
        self.base = text.clone();
        self.base_version = version;
        synced
    }

    pub(crate) fn job_input(&self, resolver: Arc<dyn InjectionResolver>) -> Option<ParseInput> {
        let prepared = self.prepared.as_ref()?;
        if self.job.is_some() || self.blocked.is_some() {
            return None;
        }
        let mut job = ned_lang::ParseJob::new(
            self.def.id,
            prepared.grammar.clone(),
            self.base.clone(),
            self.base_version,
        );
        if let Some(whole) = &self.whole {
            job.edits = whole.change.maps().to_vec();
            job.previous = Some(whole.parsed.clone());
        }
        job.max_bytes = self.whole_max;
        job.injections = Some(ned_lang::parse::InjectionSetup {
            queries: Arc::clone(&prepared.queries),
            resolver,
        });
        let change = self.pending().to_vec();
        let overrides = self
            .def
            .syntax
            .syntax
            .overrides
            .map(|kind| (kind, Arc::clone(&self.overrides), change));
        Some(ParseInput { job, overrides })
    }

    pub(crate) fn wants_parse(&self) -> bool {
        self.prepared.is_some()
            && self.blocked.is_none()
            && !self.loading
            && (self.reparse || self.version() != Some(self.base_version))
    }

    pub(crate) fn set_prepared(&mut self, prepared: Prepared) {
        self.prepared = Some(prepared);
    }

    /// `from` is the first changed override in the parsed text. Return superseded trees for the reaper.
    pub(crate) fn land(
        &mut self,
        parsed: Parsed,
        overrides: Overrides,
        from: Option<Pos>,
        change: Composed,
    ) -> Swap {
        if ned_lang::parse::reparses_fully(change.maps()) && self.base.len() > self.whole_max / 2 {
            // Edits during the parse can now force a full reparse. Apply the same limit as `sync`.
            if let Some(previous) = self.give_up_whole() {
                ned_base::defer_drop(previous);
            }
            return Swap {
                old: Some(parsed),
                chunks: Vec::new(),
                overrides_from: None,
            };
        }
        let version = parsed.tree.version();
        let (old_chunks, chunks): (Vec<ChunkTree>, Vec<ChunkTree>) = std::mem::take(&mut self.chunks)
            .into_iter()
            .partition(|c| c.version() <= version);
        self.chunks = chunks;
        self.retained.clear();
        let overrides_from = from.map(|p| change.end_to_new(p));
        let generation = overrides.generation();
        self.cache.adopt_overrides(overrides_from, generation);
        self.overrides = Arc::new(overrides);
        self.current_overrides = OnceCell::new();
        let old = self.whole.replace(Painting { parsed, change });
        self.things = None;
        self.things_building = None;
        self.tags = None;
        self.repaint();
        self.tree_epoch = self.epoch;
        Swap {
            old: old.map(|w| w.parsed),
            chunks: old_chunks,
            overrides_from,
        }
    }

    pub(crate) fn give_up_whole(&mut self) -> Option<Parsed> {
        if let Some(job) = self.job.take() {
            job.cancel.cancel();
        }
        let whole = self.whole.take()?;
        self.tree_epoch = 0;
        self.overrides = Arc::new(Overrides::new());
        self.current_overrides = OnceCell::new();
        self.things = None;
        self.things_building = None;
        self.tags = None;
        self.repaint();
        Some(whole.parsed)
    }

    pub(crate) fn set_mode(&mut self, mode: ModeId) {
        self.mode = mode;
    }

    /// A new parse can replace the tree while its index builds on the CPU pool.
    pub(crate) fn set_things(&mut self, epoch: u64, things: Arc<ThingIndex>) {
        if self.tree_epoch == epoch {
            self.things = Some(things);
            self.things_building = None;
        }
    }

    /// An edit, new parse or change of language can overtake the query.
    fn set_tags(&mut self, tree_epoch: u64, version: Version, tags: Arc<[Tag]>) {
        if self.tree_epoch == tree_epoch && self.synced() == version && self.is_fresh(version) {
            self.tags = Some((version, tags));
        }
    }

    fn tags_of(&self, version: Version) -> Option<Arc<[Tag]>> {
        self.tags
            .as_ref()
            .filter(|(v, _)| *v == version)
            .map(|(_, tags)| Arc::clone(tags))
    }
}

/// `overrides_from` is in synced text coordinates.
pub(crate) struct Swap {
    pub(crate) old: Option<Parsed>,
    pub(crate) chunks: Vec<ChunkTree>,
    pub(crate) overrides_from: Option<Pos>,
}

pub(crate) struct ParseInput {
    pub(crate) job: ned_lang::ParseJob,
    /// Previous tree's overrides and maps to the job's text, oldest first.
    pub(crate) overrides: Option<(OverrideKind, Arc<Overrides>, Vec<Arc<TxMap>>)>,
}

pub fn state(ed: &Editor, buffer: BufferId) -> Option<&SyntaxState> {
    ed.buffers.get(buffer)?.ext.get::<SyntaxState>()
}

#[derive(Debug, Default)]
struct PlainSyntax {
    overrides: Overrides,
    cache: PpssCache,
    text: bool,
    version: Option<Version>,
}

enum Since {
    Same,
    Changed(Pos),
    /// The change log no longer reaches that version.
    Lost,
}

impl Since {
    fn of(buffer: &crate::buffer::Buffer, old: Option<Version>) -> Self {
        match old {
            Some(old) if old != buffer.version() => match buffer.changes().since(old) {
                Some(changes) => changes
                    .edits()
                    .first()
                    .map_or(Self::Same, |edit| Self::Changed(edit.at.start)),
                None => Self::Lost,
            },
            _ => Self::Same,
        }
    }
}

impl PlainSyntax {
    fn follow(&mut self, text_mode: bool, version: Version, stamp: u64, since: Since) {
        if self.text != text_mode {
            self.text = text_mode;
            self.cache.clear();
        } else {
            match since {
                Since::Same => {}
                Since::Changed(first) => self.cache.invalidate_from(first, stamp),
                Since::Lost => self.cache.clear(),
            }
        }
        self.version = Some(version);
    }
}

/// The text mode syntax table is the standard table with `"` and `\` as punctuation, `'` as a word
/// constituent that is also a prefix, and five characters UAX #29 keeps inside words.
#[expect(
    clippy::expect_used,
    reason = "the descriptors are constants; a unit test builds them"
)]
static TEXT: LazyLock<SyntaxDef> = LazyLock::new(|| SyntaxDef {
    table: SyntaxTable::with_entries([
        ("\"\\", "."),
        ("'", "w p"),
        ("\u{5f3}\u{5f4}\u{b7}\u{2027}\u{ff1a}", "w"),
    ])
    .expect("valid descriptors"),
    ignore_comments: false,
    overrides: None,
    fontify: ned_lang::syntax::lang::FontifyTable::default(),
});

fn plain_def(text: bool) -> &'static SyntaxDef {
    if text { &TEXT } else { &LangSyntax::plain().syntax }
}

fn in_text_mode(ed: &Editor, b: BufferId) -> bool {
    let (Some(buffer), Some(text)) = (ed.buffers.get(b), ed.reg.modes.id("text")) else {
        return false;
    };
    crate::mode::def::derived_p(&ed.reg.modes, buffer.major, text)
}

/// Without a language, `text` and its derived modes use the text table. Others use the standard table.
pub fn with_syntax<R>(
    ed: &mut Editor,
    buffer: BufferId,
    f: impl FnOnce(&Syntax<'_>, Option<&SyntaxState>) -> R,
) -> Option<R> {
    with_syntax_ext(ed, buffer, |syntax, ext| f(syntax, ext.get::<SyntaxState>()))
}

pub fn with_syntax_ext<R>(
    ed: &mut Editor,
    buffer: BufferId,
    f: impl FnOnce(&Syntax<'_>, &crate::ext::Extensions) -> R,
) -> Option<R> {
    let text_mode = in_text_mode(ed, buffer);
    let b = ed.buffers.get_mut(buffer)?;
    if b.ext.get::<SyntaxState>().is_none() {
        let since = Since::of(b, b.ext.get::<PlainSyntax>().and_then(|plain| plain.version));
        let (version, stamp) = (b.version(), b.text().stamp());
        b.ext
            .get_or_default::<PlainSyntax>()
            .follow(text_mode, version, stamp, since);
    }
    let (text, ext) = b.text_and_ext();
    let ext: &crate::ext::Extensions = ext;
    if let Some(state) = ext.get::<SyntaxState>() {
        return Some(f(&state.syntax(text), ext));
    }
    let plain = ext.get::<PlainSyntax>()?;
    let def = plain_def(plain.text);
    Some(f(&Syntax::new(text, def, &plain.overrides, &plain.cache), ext))
}

pub fn indent_spec(ed: &Editor, buffer: BufferId, view: ViewId) -> IndentSpec {
    let mut spec = match state(ed, buffer) {
        Some(state) => IndentSpec::clone(&state.def.indent),
        None => IndentSpec::plain(),
    };
    spec.tab_width = crate::option::opt(ed, TAB_WIDTH, buffer, view);
    spec.use_tabs = crate::option::opt(ed, INDENT_TABS, buffer, view);
    spec.offset = crate::option::opt(ed, INDENT_WIDTH, buffer, view);
    spec
}

/// Prepare directive-free windows only for a fresh tree. A timeout allows fallback.
/// Text or language changes during the wait invalidate the result.
pub async fn indent_views(
    core: &AsyncCx,
    b: BufferId,
    cancel: &CancelToken,
    deadline: Option<Instant>,
    blocks: impl FnOnce(&Editor, &Text) -> Vec<Range<u32>>,
) -> Result<Option<Deferred<Vec<CodeView>>>, CmdError> {
    let expired = || deadline.is_some_and(|until| core.services().clock.now() >= until);
    let mut local = None;
    let job = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let buffer = ed.buffers.get(b)?;
        let s = state(ed, b)?;
        let rules = s.prepared()?.rules.as_ref()?;
        if !rules.transparent_preproc() || !s.is_fresh(buffer.version()) {
            return None;
        }
        let text = buffer.text();
        if text.stamp() != s.synced_text().stamp() || expired() {
            return None;
        }
        let mut blocks = blocks(ed, text);
        blocks.sort_unstable_by_key(|block| block.start);
        let language = rules.language();
        local = CodeView::prepare(&s.syntax(text), language, &blocks, FOREGROUND_BYTES, cancel);
        if local.is_some() || expired() {
            return None;
        }
        let (text, language) = (text.clone(), language.clone());
        let (def, overrides) = (s.def.clone(), s.overrides.clone());
        let (stamp, generation) = (text.stamp(), overrides.generation());
        let table = def.syntax.clone();
        // Move the structural checkpoints in constant time. Other queries can fill a new cache.
        let cache = mem::take(&mut state_mut(ed, b)?.cache);
        let stop = cancel.child();
        let work = core
            .services()
            .cpu
            .run(Prio::Interactive, stop.clone(), move |token| {
                let syntax = Syntax::new(&text, &table.syntax, &overrides, &cache);
                let views = CodeView::prepare(&syntax, &language, &blocks, Pos::MAX, token)?;
                Some((Deferred::new(views), Deferred::new(cache)))
            });
        Some((def, stamp, generation, stop, work))
    })?;
    let Some((def, stamp, generation, stop, work)) = job else {
        cancel.check()?;
        return Ok(local.map(Deferred::new));
    };
    let result = if let Some(until) = deadline {
        match select(pin!(core.sleep_until(until)), pin!(work)).await {
            Either::Right((result, _)) => result,
            Either::Left(_) => {
                stop.cancel();
                cancel.check()?;
                return Ok(None);
            }
        }
    } else {
        let _interrupt = core.keep_interruptible(cancel);
        work.await
    };
    cancel.check()?;
    let (views, mut cache) = result?.ok_or(CmdError::Cancelled)?;
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let changed = crate::edit::prepared::changed;
        let buffer = ed.buffers.get_mut(b).ok_or_else(changed)?;
        if buffer.text().stamp() != stamp {
            return Err(changed());
        }
        let s = buffer.ext.get_mut::<SyntaxState>().ok_or_else(changed)?;
        if !Arc::ptr_eq(&s.def, &def) || s.overrides.generation() != generation {
            return Err(changed());
        }
        if cache.reach() > s.cache.reach() {
            mem::swap(&mut s.cache, &mut cache);
        }
        Ok(Some(views))
    })?
}

pub(crate) fn command_token(core: &AsyncCx) -> CancelToken {
    core.invocation()
        .map_or_else(CancelToken::never, |inv| inv.cancel.clone())
}

pub async fn things(core: &AsyncCx, buffer: BufferId) -> Result<Option<Arc<ThingIndex>>, CmdError> {
    let start = core.read(|r| {
        let state = state(r.editor(), buffer)?;
        if let Some(things) = state.things() {
            return Some(Err(Arc::clone(things)));
        }
        let parsed = state.parsed()?.clone();
        let structure = Arc::clone(state.prepared()?.structure.as_ref()?);
        Some(Ok((parsed, structure, state.tree_epoch)))
    })?;
    let (parsed, structure, epoch) = match start {
        None => return Ok(None),
        Some(Err(things)) => return Ok(Some(things)),
        Some(Ok(parts)) => parts,
    };
    let index = core
        .services()
        .cpu
        .run(Prio::Interactive, command_token(core), move |_| {
            let tree = &parsed.tree;
            Arc::new(ThingIndex::build(tree.root(), &structure, tree.text()))
        })
        .await?;
    core.update(|cx| {
        if let Some(state) = state_mut(cx.editor(), buffer) {
            state.set_things(epoch, Arc::clone(&index));
        }
    })?;
    Ok(Some(index))
}

/// The cached index may be stale. On a miss, start a background build for a fresh tree
/// so the first motion can walk the tree without waiting for the index.
pub fn things_or_build(cx: &mut Cx<'_>, buffer: BufferId) -> Option<Arc<ThingIndex>> {
    let version = cx.editor().buffers.get(buffer)?.version();
    let state = state_mut(cx.editor(), buffer)?;
    if let Some(things) = state.things() {
        return Some(Arc::clone(things));
    }
    if !state.is_fresh(version) || state.things_building == Some(state.tree_epoch) {
        return None;
    }
    let parsed = state.parsed()?.clone();
    let structure = Arc::clone(state.prepared()?.structure.as_ref()?);
    let epoch = state.tree_epoch;
    state.things_building = Some(epoch);
    let sv = cx.services().clone();
    cx.spawn(
        TaskScope::Detached,
        "syntax things",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                let built = sv
                    .cpu
                    .run(Prio::Background, CancelToken::never(), move |_| {
                        let tree = &parsed.tree;
                        Arc::new(ThingIndex::build(tree.root(), &structure, tree.text()))
                    })
                    .await;
                if let Ok(index) = built {
                    let _ = core.update(|cx| {
                        if let Some(state) = state_mut(cx.editor(), buffer) {
                            state.set_things(epoch, index);
                        }
                    });
                }
            })
        },
    );
    None
}

pub(crate) fn state_mut(ed: &mut Editor, buffer: BufferId) -> Option<&mut SyntaxState> {
    ed.buffers.get_mut(buffer)?.ext.get_mut::<SyntaxState>()
}

/// Waits for a fresh tree and caches definitions until the next commit.
pub async fn tags(core: &AsyncCx, buffer: BufferId) -> Result<Arc<[Tag]>, CmdError> {
    let version = super::barrier::await_tree(core, buffer).await?;
    let start = core.read(|r| -> Result<Result<_, Arc<[Tag]>>, CmdError> {
        let state = state(r.editor(), buffer).ok_or_else(no_language)?;
        if let Some(tags) = state.tags_of(version) {
            return Ok(Err(tags));
        }
        let parsed = state.parsed().filter(|p| p.tree.version() == version).cloned();
        let structure = state.prepared().and_then(|p| p.structure.clone());
        Ok(Ok(parsed
            .zip(state.queries().cloned())
            .map(|(p, q)| (p, q, structure, state.tree_epoch))))
    })??;
    let (parsed, queries, structure, tree_epoch) = match start {
        Err(tags) => return Ok(tags),
        Ok(None) => return Ok(Arc::from(Vec::new())),
        Ok(Some(parts)) => parts,
    };
    let tags: Arc<[Tag]> = core
        .services()
        .cpu
        .run(Prio::Interactive, command_token(core), move |_| {
            queries.complete();
            Arc::from(compute_tags(&parsed, &queries, structure.as_deref()))
        })
        .await?;
    core.update(|cx| {
        if let Some(state) = state_mut(cx.editor(), buffer) {
            state.set_tags(tree_epoch, version, Arc::clone(&tags));
        }
    })?;
    Ok(tags)
}

/// Multiline folds in text order, outermost first for equal starts. `None` tells the caller
/// to fall back to indentation. An empty list means the query ran and found no folds.
pub async fn folds(
    core: &AsyncCx,
    buffer: BufferId,
    within: Range<Pos>,
) -> Result<Option<Vec<Range<Pos>>>, CmdError> {
    let known = core.read(|r| state(r.editor(), buffer).map(|s| s.queries().cloned()))?;
    match known {
        None => return Ok(None),
        Some(Some(queries)) if queries.is_complete() && queries.get(QueryKind::Folds).is_none() => {
            return Ok(None);
        }
        Some(_) => {}
    }
    let version = super::barrier::await_tree(core, buffer).await?;
    let start = core.read(|r| {
        let state = state(r.editor(), buffer)?;
        let parsed = state.parsed().filter(|p| p.tree.version() == version).cloned();
        Some(parsed.zip(state.queries().cloned()))
    })?;
    let Some((parsed, queries)) = start.flatten() else {
        return Ok(None);
    };
    let folds = core
        .services()
        .cpu
        .run(Prio::Interactive, command_token(core), move |_| {
            queries.complete();
            queries
                .get(QueryKind::Folds)
                .map(|query| fold_ranges(&parsed, query, within))
        })
        .await?;
    Ok(folds)
}

/// Each match contributes one multiline range covering all its `@fold` captures.
fn fold_ranges(parsed: &Parsed, query: &ned_lang::query::LangQuery, within: Range<Pos>) -> Vec<Range<Pos>> {
    let tree = &parsed.tree;
    let text = tree.text();
    let raw = query.query();
    let Some(fold) = raw.capture_index_for_name("fold") else {
        return Vec::new();
    };
    let mut cursor = QueryCursor::new();
    let mut found = Vec::new();
    let within = within.start.min(text.len())..within.end.min(text.len());
    if within.is_empty() {
        return found;
    }
    // A byte limit can start a repeated capture in the middle of a run of siblings.
    // Match the whole run before testing whether it touches the requested line.
    let repeated = (0..raw.pattern_count()).any(|pattern| {
        matches!(
            raw.capture_quantifiers(pattern)[fold as usize],
            CaptureQuantifier::OneOrMore | CaptureQuantifier::ZeroOrMore
        )
    });
    let search = if repeated { 0..text.len() } else { within.clone() };
    let _ = query.for_each_match(&mut cursor, tree.root(), text, search, |m| {
        let range = m
            .nodes(fold)
            .map(|c| c.range.clone())
            .reduce(|a, b| a.start.min(b.start)..a.end.max(b.end));
        if let Some(r) = range
            && r.start < within.end
            && within.start < r.end
            && text.line_of(r.start) < text.line_of(r.end.saturating_sub(1))
        {
            found.push(r);
        }
        ControlFlow::Continue(())
    });
    found.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    found.dedup();
    found
}

fn no_language() -> CmdError {
    CmdError::user("The buffer has no language")
}

struct Found {
    range: Range<Pos>,
    kind: Arc<str>,
    name_range: Range<Pos>,
    qualifiers: Vec<Arc<str>>,
}

/// Without a tags query, use defuns with a `name` field.
pub fn compute_tags(parsed: &Parsed, queries: &QuerySet, structure: Option<&CompiledStructure>) -> Vec<Tag> {
    let mut found = match queries.get(QueryKind::Tags) {
        Some(query) => query_tags(parsed, query),
        None => structure.map_or_else(Vec::new, |structure| defun_tags(parsed, structure)),
    };
    let tree = &parsed.tree;
    let text = tree.text();
    found.sort_by_key(|f| (f.range.start, std::cmp::Reverse(f.range.end)));
    found.dedup_by(|a, b| a.range == b.range && a.name_range == b.name_range);
    let mut tags = Vec::with_capacity(found.len());
    let mut open: Vec<(Pos, Arc<str>)> = Vec::new();
    // Avoid allocating an empty path for every top-level definition.
    let top_level: Arc<[Arc<str>]> = Arc::from([]);
    for Found {
        range,
        kind,
        name_range,
        qualifiers,
    } in found
    {
        open.retain(|(end, _)| *end > range.start);
        open.extend(qualifiers.into_iter().map(|name| (range.end, name)));
        let name: Arc<str> = Arc::from(text.slice(name_range.clone()).to_string());
        let path: Arc<[Arc<str>]> = if open.is_empty() {
            Arc::clone(&top_level)
        } else {
            open.iter().map(|(_, name)| Arc::clone(name)).collect()
        };
        open.push((range.end, Arc::clone(&name)));
        tags.push(Tag {
            name,
            kind,
            range,
            name_range,
            path,
        });
    }
    tags
}

/// A C or C++ function declarator can sit inside pointer or reference declarators. Only a function
/// definition enclosing that chain supplies a body. A prototype keeps the range of its name.
fn function_scope(declarator: tree_sitter::Node<'_>) -> Option<Range<Pos>> {
    let owner = std::iter::successors(declarator.parent(), tree_sitter::Node::parent)
        .find(|node| !node.kind().ends_with("_declarator"))?;
    (owner.kind() == "function_definition").then(|| owner.byte_range())
}

/// Some queries capture the name itself as the definition and omit `@name`.
fn query_tags(parsed: &Parsed, query: &ned_lang::query::LangQuery) -> Vec<Found> {
    let tree = &parsed.tree;
    let text = tree.text();
    let kinds: Vec<Option<Arc<str>>> = query
        .query()
        .capture_names()
        .iter()
        .map(|name| name.strip_prefix("definition.").map(Arc::from))
        .collect();
    let name_index = query.query().capture_index_for_name("name");
    let scope_index = query.query().capture_index_for_name("scope.declarator");
    let mut cursor = QueryCursor::new();
    let mut found = Vec::new();
    for m in query.matches(&mut cursor, tree.root(), text, 0..text.len()) {
        let mut scope = None;
        let mut definition = None;
        let mut name = None;
        for capture in &m.captures {
            if let Some(Some(kind)) = kinds.get(capture.index as usize) {
                definition = Some((capture, kind));
            } else if Some(capture.index) == name_index {
                name = Some(capture.range.clone());
            } else if Some(capture.index) == scope_index {
                scope = function_scope(capture.node);
            }
        }
        if let Some((capture, kind)) = definition {
            let mut qualifiers = Vec::new();
            let mut node = capture.node;
            let mut range = capture.range.clone();
            // C++ nests the rest of a qualified name in each successive name field.
            // Keep the leaf as the lookup key and the scopes after any enclosing namespace.
            while scope_index.is_some()
                && node.kind() == "qualified_identifier"
                && let Some(child) = node.child_by_field_name("name")
            {
                if let Some(part) = node.child_by_field_name("scope") {
                    qualifiers.push(Arc::from(text.slice(part.byte_range()).to_string()));
                }
                node = child;
                range = node.byte_range();
            }
            let name_range = name.unwrap_or_else(|| range.clone());
            found.push(Found {
                range: scope.unwrap_or(range),
                kind: Arc::clone(kind),
                name_range,
                qualifiers,
            });
        }
    }
    found
}

fn defun_tags(parsed: &Parsed, structure: &CompiledStructure) -> Vec<Found> {
    let Some(defun) = structure.pred(Thing::Defun) else {
        return Vec::new();
    };
    let tree = &parsed.tree;
    let text = tree.text();
    let source = |node: tree_sitter::Node<'_>| text.slice(node.byte_range()).to_string();
    let kind: Arc<str> = Arc::from(DEFUN_KIND);
    let mut found = Vec::new();
    let mut cursor = tree.root().walk();
    loop {
        let node = cursor.node();
        if defun.matches(node, &source)
            && let Some(name) = node.child_by_field_name("name")
        {
            found.push(Found {
                range: node.byte_range(),
                kind: Arc::clone(&kind),
                name_range: name.byte_range(),
                qualifiers: Vec::new(),
            });
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return found;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// `syntax::install` registers these options before language modes set the indentation step.
pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
pub(crate) mod fixtures {
    use ned_lang::grammar::dynamic::LocalRunner;
    use ned_lang::query::QueryFiles;
    use ned_lang::{GrammarConfig, Grammars, Languages, Queries, run_parse};

    use super::*;

    pub(crate) fn grammars() -> Grammars {
        Grammars::new(GrammarConfig::new(None, Arc::new(LocalRunner)))
    }

    pub(crate) fn parse(language: &str, source: &str) -> (Arc<LanguageDef>, Prepared, Parsed) {
        parse_with(language, source, &[])
    }

    fn parse_with(language: &str, source: &str, injected: &[&str]) -> (Arc<LanguageDef>, Prepared, Parsed) {
        let languages = Languages::builtin().expect("the built-in languages");
        let def = languages
            .get(languages.by_name(language).expect("built in"))
            .expect("defined");
        let queries = Queries::new(QueryFiles::embedded());
        let grammars = grammars();
        for name in injected {
            let other = languages
                .get(languages.by_name(name).expect("built in"))
                .expect("defined");
            queries.prepare(&other, &grammars).expect("prepared");
        }
        let set = queries.prepare(&def, &grammars).expect("prepared");
        let prepared = Prepared {
            grammar: set.grammar().clone(),
            structure: def.structure.compile(set.grammar().language()).ok().map(Arc::new),
            rules: None,
            queries: set,
        };
        let mut job =
            ned_lang::ParseJob::new(def.id, prepared.grammar.clone(), Text::from(source), Version(1));
        if !injected.is_empty() {
            job.injections = Some(ned_lang::parse::InjectionSetup {
                queries: Arc::clone(&prepared.queries),
                resolver: Arc::new(ned_lang::inject::LoadedLanguages {
                    languages: Arc::new(languages),
                    grammars,
                    queries: Arc::new(queries),
                }),
            });
        }
        let out = run_parse(job, &CancelToken::never()).expect("parsed");
        (def, prepared, out.parsed)
    }

    pub(crate) fn parsed_state(language: &str, source: &str) -> SyntaxState {
        state_of(language, source, &[])
    }

    pub(crate) fn injected_state(language: &str, source: &str, injected: &[&str]) -> SyntaxState {
        state_of(language, source, injected)
    }

    fn state_of(language: &str, source: &str, injected: &[&str]) -> SyntaxState {
        let (def, prepared, parsed) = parse_with(language, source, injected);
        let text = Text::from(source);
        let mut state = SyntaxState::new(def, ModeId(0), &text, Version(1));
        state.set_prepared(prepared);
        state.land(parsed, Overrides::new(), None, Composed::new(text, Version(1)));
        state
    }
}

#[cfg(test)]
mod tests {
    use ned_lang::inject::LoadedLanguages;
    use ned_lang::query::QueryFiles;
    use ned_lang::{Languages, Queries, run_parse};
    use ned_text::ChangeLog;

    use super::fixtures::{grammars, parse, parsed_state};
    use super::*;

    #[test]
    fn dropping_the_editor_state_cancels_unfinished_fontification() {
        let mut state = parsed_state("json", "[]");
        let parse = CancelToken::detached();
        let checkpoints = CancelToken::detached();
        state.job = Some(Job {
            serial: 1,
            change: Composed::new(state.base.clone(), state.base_version),
            cancel: parse.clone(),
        });
        state.fontify.builder = Some((2, checkpoints.clone()));
        drop(state);
        assert!(parse.is_cancelled());
        assert!(checkpoints.is_cancelled());
    }

    #[test]
    fn qualified_methods_keep_their_short_name_and_full_path() {
        let (_, prepared, parsed) = parse(
            "cpp",
            "namespace geo { int Shape::area() const { return 1; } }\n\
             geo::Shape::~Shape() {}\n\
             bool geo::Shape::operator==(int) const { return true; }",
        );
        prepared.queries.complete();
        let tags = compute_tags(&parsed, &prepared.queries, None);
        for name in ["area", "~Shape", "operator=="] {
            let tag = tags.iter().find(|t| &*t.name == name).expect("method");
            let path: Vec<&str> = tag.path.iter().map(AsRef::as_ref).collect();
            assert_eq!(path, ["geo", "Shape"]);
        }
    }

    #[test]
    fn tags_are_specific_to_the_parse_and_the_synced_version() {
        let original = parsed_state("rust", "fn x() {}");
        let mut replacement = parsed_state("c", "fn x() {}");
        replacement.set_tags(original.tree_epoch, Version(1), Arc::from([]));
        assert!(
            replacement.tags().is_none(),
            "different language, same text version"
        );
        replacement.set_tags(replacement.tree_epoch, Version(1), Arc::from([]));
        assert!(replacement.tags().is_some());
        replacement.sync(&Text::from("int x;"), Version(2), None);
        assert!(replacement.tags().is_none());
        let (_, _, parsed) = parse("c", "fn x() {}");
        replacement.land(
            parsed,
            Overrides::new(),
            None,
            Composed::new(Text::from("fn x() {}"), Version(1)),
        );
        assert!(replacement.tags_of(Version(1)).is_none());
    }

    #[test]
    fn a_catch_up_maps_the_tree_to_the_current_text_and_a_landing_drops_what_it_covers() {
        let (def, prepared, parsed) = parse("rust", "fn a() {}\n");
        let mut text = Text::from("fn a() {}\n");
        let mut log = ChangeLog::new();
        let mut state = SyntaxState::new(Arc::clone(&def), ModeId(0), &text, Version(1));
        state.set_prepared(prepared);
        let first = Composed::new(text.clone(), Version(1));
        assert!(state.land(parsed, Overrides::new(), None, first).old.is_none());
        assert!(state.is_fresh(Version(1)));
        assert!(!state.wants_parse());
        let painted = state.epoch();

        let mut b = ChangeSet::builder(text.len());
        b.insert(0, "// x\n");
        let changes = b.build();
        changes.apply(&mut text);
        log.record(Version(2), Arc::new(changes));
        state.sync(&text, Version(2), log.since(Version(1)));
        assert_eq!(state.pending().len(), 1, "one map for the catch-up");
        assert_eq!(
            state.pending()[0].forward(1),
            6,
            "the tree's text moved past the insertion"
        );
        assert!(state.wants_parse() && !state.is_fresh(Version(2)));

        let resolver = Arc::new(LoadedLanguages {
            languages: Arc::new(Languages::builtin().expect("built in")),
            grammars: grammars(),
            queries: Arc::new(Queries::new(QueryFiles::embedded())),
        });
        let input = state.job_input(resolver).expect("a job may start");
        assert_eq!(input.job.version, Version(2));
        assert_eq!(input.job.edits.len(), 1, "the incremental parse replays the map");
        let change = Composed::new(input.job.text.clone(), input.job.version);
        let out = run_parse(input.job, &CancelToken::never()).expect("parsed");
        let swap = state.land(out.parsed, Overrides::new(), None, change);
        assert!(swap.old.is_some(), "the replaced parse goes to the reaper");
        assert!(state.pending().is_empty() && state.is_fresh(Version(2)));
        assert_ne!(state.epoch(), painted, "the decorator paints the new tree");
    }

    #[test]
    fn a_change_that_makes_the_next_parse_full_lets_a_large_tree_go_first() {
        let source = "fn a() {}\n".repeat(30_000);
        for (limit, kept) in [(usize::MAX, true), (source.len(), false)] {
            let (def, prepared, parsed) = parse("rust", &source);
            let mut text = Text::from(source.as_str());
            let mut log = ChangeLog::new();
            let mut state = SyntaxState::new(Arc::clone(&def), ModeId(0), &text, Version(1));
            state.set_prepared(prepared);
            state.whole_max = limit;
            state.land(
                parsed,
                Overrides::new(),
                None,
                Composed::new(text.clone(), Version(1)),
            );
            let mut b = ChangeSet::builder(text.len());
            for line in 0..ned_lang::parse::FULL_REPARSE_EDITS + 1 {
                b.replace(line * 10 + 3..line * 10 + 4, "b");
            }
            let changes = b.build();
            changes.apply(&mut text);
            log.record(Version(2), Arc::new(changes));
            let synced = state.sync(&text, Version(2), log.since(Version(1)));
            assert_eq!(synced.given_up.is_none(), kept, "limit {limit}");
            assert_eq!(state.whole().is_some(), kept);
            assert!(state.wants_parse(), "a parse builds the next tree");
        }
    }

    fn large_parse() -> (SyntaxState, Parsed, Text) {
        let (def, prepared, parsed) = parse("rust", "fn a() {}\n");
        // Shared rope nodes make a line near 4 GiB without allocating it.
        let mut text = Text::from("x");
        for _ in 0..32 {
            text = text.appended(&text);
        }
        let mut b = ChangeSet::builder(text.len());
        b.delete(0..1);
        b.build().apply(&mut text);
        let mut state = SyntaxState::new(def, ModeId(0), &text, Version(1));
        state.set_prepared(prepared);
        state.whole_max = text.len();
        (state, parsed, text)
    }

    fn sync_oversized_edit(state: &mut SyntaxState, mut text: Text) -> Synced {
        // Two bytes in front, two off the end: the text in between is too large to replay.
        let end = text.len();
        let mut b = ChangeSet::builder(end);
        b.insert(0, "ab");
        b.delete(end - 2..end);
        let changes = b.build();
        changes.apply(&mut text);
        let mut log = ChangeLog::new();
        log.record(Version(2), Arc::new(changes));
        state.sync(&text, Version(2), log.since(Version(1)))
    }

    #[test]
    fn an_edit_tree_sitter_cannot_replay_during_the_first_parse_lets_its_tree_go() {
        if usize::BITS <= u32::BITS {
            return;
        }
        let (mut state, parsed, text) = large_parse();
        state.job = Some(Job {
            serial: 1,
            change: Composed::new(text.clone(), Version(1)),
            cancel: CancelToken::never(),
        });
        sync_oversized_edit(&mut state, text);
        let change = state.job.take().expect("the first parse is still out").change;
        let swap = state.land(parsed, Overrides::new(), None, change);
        assert!(swap.old.is_some(), "the landed tree goes to the reaper");
        assert!(state.whole().is_none());
        let resolver = Arc::new(LoadedLanguages {
            languages: Arc::new(Languages::builtin().expect("built in")),
            grammars: grammars(),
            queries: Arc::new(Queries::new(QueryFiles::embedded())),
        });
        let input = state.job_input(resolver).expect("the next parse");
        assert!(input.job.previous.is_none(), "the full parse keeps no old tree");
    }

    #[test]
    fn a_text_no_change_log_reaches_is_mapped_through_its_common_ends() {
        let (def, prepared, parsed) = parse("rust", "fn a() {}\n");
        let text = Text::from("fn a() {}\n");
        let mut state = SyntaxState::new(def, ModeId(0), &text, Version(1));
        state.set_prepared(prepared);
        state.land(parsed, Overrides::new(), None, Composed::new(text, Version(1)));
        // A log that starts at version 7 cannot map from version 1 (a revert reset it).
        let mut log = ChangeLog::new();
        let mut b = ChangeSet::builder(10);
        b.insert(0, "x");
        log.record(Version(7), Arc::new(b.build()));
        let synced = state.sync(&Text::from("xfn a() {}\n"), Version(7), log.since(Version(1)));
        assert!(synced.synthetic);
        assert!(state.tree().is_some(), "the tree still paints");
        assert_eq!(state.pending()[0].forward(3), 4, "through the text's common ends");
        assert!(state.wants_parse());
    }

    #[test]
    fn a_landing_keeps_the_reparse_injected_languages_asked_for_while_its_job_ran() {
        let source = "fn a() {}\n";
        let mut state = parsed_state("rust", source);
        assert!(!state.wants_parse(), "fresh");
        state.reparse = true;
        let (_, _, parsed) = parse("rust", source);
        state.land(
            parsed,
            Overrides::new(),
            None,
            Composed::new(Text::from(source), Version(1)),
        );
        assert!(
            state.wants_parse(),
            "the job that searches the language is still to come"
        );
    }

    #[test]
    fn edits_during_the_first_parse_are_mapped_onto_its_tree() {
        let source = "fn a() {}\n";
        let (def, prepared, _) = parse("rust", source);
        let mut text = Text::from(source);
        let mut log = ChangeLog::new();
        let mut state = SyntaxState::new(Arc::clone(&def), ModeId(0), &text, Version(1));
        let grammar = prepared.grammar.clone();
        state.set_prepared(prepared);
        let resolver = || {
            Arc::new(LoadedLanguages {
                languages: Arc::new(Languages::builtin().expect("built in")),
                grammars: grammars(),
                queries: Arc::new(Queries::new(QueryFiles::embedded())),
            })
        };
        let input = state.job_input(resolver()).expect("a job may start");
        state.job = Some(Job {
            serial: 1,
            change: Composed::new(text.clone(), Version(1)),
            cancel: CancelToken::never(),
        });
        let mut b = ChangeSet::builder(text.len());
        b.insert(0, "// x\n");
        let changes = b.build();
        changes.apply(&mut text);
        log.record(Version(2), Arc::new(changes));
        state.sync(&text, Version(2), log.since(Version(1)));
        let out = run_parse(input.job, &CancelToken::never()).expect("parsed");
        let change = state.job.take().expect("the job").change;
        state.land(out.parsed, Overrides::new(), None, change);
        assert_eq!(state.pending().len(), 1, "the edit is mapped onto the first tree");
        assert_eq!(
            state.pending()[0].forward(1),
            6,
            "the tree's text moved past the insertion"
        );

        let input = state.job_input(resolver()).expect("the next parse");
        assert_eq!(input.job.edits.len(), 1, "the incremental parse replays the edit");
        let out = run_parse(input.job, &CancelToken::never()).expect("parsed");
        let fresh = run_parse(
            ned_lang::ParseJob::new(def.id, grammar, text.clone(), Version(2)),
            &CancelToken::never(),
        )
        .expect("parsed");
        assert_eq!(
            out.parsed.tree.root().to_sexp(),
            fresh.parsed.tree.root().to_sexp(),
            "the incremental tree is the text's"
        );
    }
}
