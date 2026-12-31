// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Cross references from the language server, with index and grep fallbacks.
//! Prefer visiting buffers over disk for summaries. The picker can show locations
//! before the source lines arrive.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{
    StreamExt,
    future::LocalBoxFuture,
    stream::{self, LocalBoxStream},
};
use ned_base::{
    BatchLimits, BufferId, CancelToken, ColumnUnit, Deferred, FaceId, ItemKey, Pos, Prio, ViewId,
};
use ned_complete::pickers::references as picker;
use ned_complete::source::{CandidateBatch, CandidateSink, Category, SourceRequest, StreamingSource};
use ned_complete::symbol_index::{self, Symbol, SymbolAt, SymbolIndex, UseFiles, Uses, WholeSymbol};
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::command::args::{Args, cancellable};
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::{Caps, Origin};
use ned_core::face::ensure_face;
use ned_core::files::visit;
use ned_core::list::index::{ItemSlots, PreparedItems};
use ned_core::list::locations::PreparedLocations;
use ned_core::list::target::{ExistingFiles, visit_target};

use ned_core::list::{FileRef, Item, ItemKind, ListBehavior, LocPos, Target, Visit};
use ned_core::mode::activate;
use ned_core::project::links::{self, Members};
use ned_core::prompt::Asker;
use ned_core::redisplay::modeline::WorkNotice;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::languages::language_def;
use ned_core::view::jumps::{self, LookupList};
use ned_core::view::{DisplayAction, DisplayParams, display_buffer, display_unselected};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_lang::syntax::lang::LangSyntax;
use ned_lang::syntax::table::{Class, SyntaxTable};
use ned_lsp::lsp_types::{self, GotoDefinitionResponse, Location, ShowDocumentParams, request as req};
use ned_lsp::{LspError, PositionEncoding, Uri};
use ned_platform::fs::Bytes;
use ned_text::decor::store::PreparedHighlights;
use ned_text::{HistoryPolicy, PreparedChange, Selection, SelectionSet, Text};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use tokio::time::Instant;

use crate::attach::{self, Prepared};
use crate::file_at_point::{self, AtPoint};
use crate::lookup::{LookupError, lookup};
use crate::moved::{Asked, Moves};
use crate::util::{provider_enabled, run_at};

pub const MODE: &str = ned_core::list::RESULTS_MODE;

pub const BUFFER: &str = "references";

const KIND: &str = ned_core::list::RESULTS_KIND;

const NAMESPACE: &str = "references";

const MATCH_FACE: &str = "match";

/// Batch size limiting how many files are held while extracting summaries.
const SUMMARY_BATCH: usize = 8;

/// The cap applies only to summaries. Larger files still get jump targets.
const SUMMARY_FILE_LIMIT: u64 = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LookupKind {
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
    /// Includes the declaration in the server results.
    References,
}

impl LookupKind {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Definition => "Definition",
            Self::Declaration => "Declaration",
            Self::TypeDefinition => "Type definition",
            Self::Implementation => "Implementation",
            Self::References => "References",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            LookupKind::Definition => "definitions",
            LookupKind::Declaration => "declarations",
            LookupKind::TypeDefinition => "type definitions",
            LookupKind::Implementation => "implementations",
            LookupKind::References => "references",
        }
    }

    fn offered(self, caps: &lsp_types::ServerCapabilities) -> bool {
        match self {
            LookupKind::Definition => provider_enabled(caps.definition_provider.as_ref()),
            LookupKind::References => provider_enabled(caps.references_provider.as_ref()),
            LookupKind::Declaration => caps
                .declaration_provider
                .as_ref()
                .is_some_and(|p| !matches!(p, lsp_types::DeclarationCapability::Simple(false))),
            LookupKind::TypeDefinition => caps
                .type_definition_provider
                .as_ref()
                .is_some_and(|p| !matches!(p, lsp_types::TypeDefinitionProviderCapability::Simple(false))),
            LookupKind::Implementation => caps
                .implementation_provider
                .as_ref()
                .is_some_and(|p| !matches!(p, lsp_types::ImplementationProviderCapability::Simple(false))),
        }
    }
}

pub use ned_complete::pickers::references::ReferenceEntry as DefinitionItem;

/// Waits for line summaries even for a single result. The picker can show locations sooner.
pub async fn find(
    core: &AsyncCx,
    buffer: BufferId,
    pos: Pos,
    kind: LookupKind,
) -> Result<Vec<DefinitionItem>, CmdError> {
    let cancel = core
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel);
    find_items(core, buffer, pos, kind, &cancel)
        .await?
        .summaries(core, &cancel)
        .await
}

async fn find_items(
    core: &AsyncCx,
    buffer: BufferId,
    pos: Pos,
    kind: LookupKind,
    cancel: &CancelToken,
) -> Result<Places, LookupError> {
    let ms = core
        .read(|r| attach::request_timeout_ms(r.editor()))
        .map_err(CmdError::from)?;
    let deadline = Instant::now() + Duration::from_millis(ms);
    let prepared = tokio::time::timeout_at(deadline, attach::prepare(core, buffer, cancel))
        .await
        .map_err(|err| CmdError::failed(ned_base::ErrorKind::Timeout, &err))??;
    let offered = prepared
        .server
        .capabilities()
        .is_some_and(|caps| kind.offered(&caps));
    if !offered {
        return Err(CmdError::user(format!("{} finds no {}", prepared.server.name(), kind.noun())).into());
    }
    let _activity = attach::waiting(core, &prepared.server, kind.noun())?;
    let asked = core
        .read(|r| Asked::of(r.editor(), &prepared.server))
        .map_err(CmdError::from)?;
    let found = lookup(
        core,
        &prepared.server,
        kind.noun(),
        request(&prepared, pos, kind, cancel, deadline),
        |answer| match answer {
            None => true,
            Some(GotoDefinitionResponse::Scalar(_)) => false,
            Some(GotoDefinitionResponse::Array(locations)) => locations.is_empty(),
            Some(GotoDefinitionResponse::Link(links)) => links.is_empty(),
        },
    )
    .await?;
    let moves = core
        .update(|cx| asked.moves(cx.editor()))
        .map_err(CmdError::from)?;
    Ok(places_of(core, found, moves, prepared.encoding, cancel).await?)
}

/// Skip summaries for a single result because [`present`] jumps there directly.
pub(crate) async fn items_of(
    core: &AsyncCx,
    prepared: &Prepared,
    locations: Vec<Location>,
    cancel: &CancelToken,
) -> Result<Vec<DefinitionItem>, CmdError> {
    let encoding = prepared.encoding;
    let places = places_of(
        core,
        Some(GotoDefinitionResponse::Array(locations)),
        Moves::default(),
        encoding,
        cancel,
    )
    .await?;
    if places.items.len() <= 1 {
        return Ok(places.items.into_inner());
    }
    places.summaries(core, cancel).await
}

struct Places {
    items: Deferred<Vec<DefinitionItem>>,
    details: Details,
}

impl Places {
    async fn summaries(self, core: &AsyncCx, cancel: &CancelToken) -> Result<Vec<DefinitionItem>, CmdError> {
        let mut items = self.items;
        let mut batches = self.details.read(core, cancel).ready_chunks(16);
        while let Some(updates) = batches.next().await {
            items = core
                .services()
                .cpu
                .run(Prio::Interactive, cancel.clone(), move |_| {
                    update_rows(items, updates)
                })
                .await??;
        }
        Ok(items.into_inner())
    }
}

struct ServerFile {
    path: PathBuf,
    hits: Vec<(usize, lsp_types::Range)>,
}

fn location_item(path: &Path, range: lsp_types::Range, encoding: PositionEncoding) -> DefinitionItem {
    DefinitionItem {
        target: Target::Location {
            file: FileRef::Path(path.to_owned()),
            at: attach::loc_pos(range.start, encoding),
            end: Some(attach::loc_pos(range.end, encoding)),
        },
        summary: Arc::default(),
        matched: SmallVec::new(),
    }
}

/// Keep the original indices so asynchronous file reads update the right rows.
fn places(locations: Vec<Location>, moves: &Moves, encoding: PositionEncoding) -> Places {
    let mut items = Vec::new();
    let groups = file_groups(locations.into_iter().filter_map(|location| {
        let path = Uri::from(&location.uri).to_file_path()?;
        let range = moves.range(&path, encoding, location.range)?;
        let index = items.len();
        items.push(location_item(&path, range, encoding));
        Some((path, (index, range)))
    }));
    let files = groups
        .into_iter()
        .map(|(path, hits)| ServerFile { path, hits })
        .collect();
    Places {
        items: Deferred::new(items),
        details: Details::Server(Arc::new(Deferred::new(files)), encoding),
    }
}

async fn places_of(
    core: &AsyncCx,
    found: Option<GotoDefinitionResponse>,
    moves: Moves,
    encoding: PositionEncoding,
    cancel: &CancelToken,
) -> Result<Places, CmdError> {
    Ok(core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            places(locations_of(found), &moves, encoding)
        })
        .await?)
}

/// All hits in the same part of a line share a bounded excerpt. A rope on
/// long lines avoids walking a multi-megabyte prefix for every column.
const SUMMARY_BYTES: usize = 512;

struct LineMatch {
    index: usize,
    line: u32,
    start: u32,
    end: Option<u32>,
}

fn excerpt(len: usize, start: usize, boundary: impl Fn(usize) -> usize) -> Range<usize> {
    if len <= SUMMARY_BYTES {
        return 0..len;
    }
    // Half-window overlap leaves context on the right even for a hit at a boundary.
    let step = SUMMARY_BYTES / 2;
    let from = boundary((start.saturating_sub(step / 2) / step) * step);
    from..boundary((from + SUMMARY_BYTES).min(len))
}

fn summarize(line: &str, hits: &[LineMatch], items: &mut [DefinitionItem], encoding: PositionEncoding) {
    let trimmed = line.trim();
    let lead = line.len() - line.trim_start().len();
    let text = Text::from(line);
    let boundary = |at: usize| text.floor_char_boundary(lead + at) - lead;
    let offset = |col| {
        encoding
            .offset(&text, lsp_types::Position::new(0, col))
            .saturating_sub(lead)
    };
    let mut excerpts = FxHashMap::default();
    for hit in hits {
        let start = offset(hit.start).min(trimmed.len());
        let Range { start: from, end: to } = excerpt(trimmed.len(), start, boundary);
        let item = &mut items[hit.index];
        item.summary = Arc::clone(
            excerpts
                .entry(from)
                .or_insert_with(|| Arc::from(&trimmed[from..to])),
        );
        if let Some(end) = hit.end.map(offset)
            && start < end.min(to)
        {
            item.matched
                .push((start - from) as u32..(end.min(to) - from) as u32);
        }
    }
}

async fn request(
    prepared: &Prepared,
    pos: Pos,
    kind: LookupKind,
    cancel: &CancelToken,
    deadline: Instant,
) -> Result<Option<GotoDefinitionResponse>, LspError> {
    let goto = || lsp_types::GotoDefinitionParams {
        text_document_position_params: prepared.at(pos),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let server = &prepared.server;
    match kind {
        LookupKind::Definition => {
            server
                .request_until::<req::GotoDefinition>(goto(), cancel, deadline)
                .await
        }
        LookupKind::Declaration => {
            server
                .request_until::<req::GotoDeclaration>(goto(), cancel, deadline)
                .await
        }
        LookupKind::TypeDefinition => {
            server
                .request_until::<req::GotoTypeDefinition>(goto(), cancel, deadline)
                .await
        }
        LookupKind::Implementation => {
            server
                .request_until::<req::GotoImplementation>(goto(), cancel, deadline)
                .await
        }
        LookupKind::References => {
            let params = lsp_types::ReferenceParams {
                text_document_position: prepared.at(pos),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: lsp_types::ReferenceContext {
                    include_declaration: true,
                },
            };
            server
                .request_until::<req::References>(params, cancel, deadline)
                .await
                .map(|locations| locations.map(GotoDefinitionResponse::Array))
        }
    }
}

pub(crate) fn locations_of(found: Option<GotoDefinitionResponse>) -> Vec<Location> {
    match found {
        None => Vec::new(),
        Some(GotoDefinitionResponse::Scalar(location)) => vec![location],
        Some(GotoDefinitionResponse::Array(locations)) => locations,
        Some(GotoDefinitionResponse::Link(links)) => links
            .into_iter()
            .map(|link| Location {
                uri: link.target_uri,
                range: link.target_selection_range,
            })
            .collect(),
    }
}

enum Lines {
    Visited(Text),
    Read(Bytes),
}

impl Lines {
    /// Decode files with a byte-order mark as a visit would. Otherwise decode only requested lines.
    fn decoded(self) -> Lines {
        const MARKS: [&[u8]; 3] = [b"\xEF\xBB\xBF", b"\xFF\xFE", b"\xFE\xFF"];
        match self {
            Lines::Read(bytes) if MARKS.iter().any(|mark| bytes.starts_with(mark)) => {
                match ned_core::files::encoding::decode(&bytes) {
                    Ok((text, _)) => Lines::Visited(text),
                    Err(_) => Lines::Read(bytes),
                }
            }
            lines => lines,
        }
    }
}

type Update = Deferred<Vec<(usize, DefinitionItem)>>;
type Updates<'a> = LocalBoxStream<'a, Result<Update, CmdError>>;

fn update_rows(
    mut items: Deferred<Vec<DefinitionItem>>,
    batches: Vec<Result<Update, CmdError>>,
) -> Result<Deferred<Vec<DefinitionItem>>, CmdError> {
    for batch in batches {
        for (i, row) in batch?.into_inner() {
            if i == items.len() {
                items.push(row);
            } else {
                let item = &mut items[i];
                item.summary = row.summary;
                item.matched = row.matched;
            }
        }
    }
    Ok(items)
}

impl ServerFile {
    fn summaries(&self, source: Lines, encoding: PositionEncoding) -> Update {
        let mut items = Vec::with_capacity(self.hits.len());
        let mut hits = Vec::with_capacity(self.hits.len());
        for (_, range) in &self.hits {
            hits.push(LineMatch {
                index: items.len(),
                line: range.start.line,
                start: range.start.character,
                end: (range.start.line == range.end.line).then_some(range.end.character),
            });
            items.push(location_item(&self.path, *range, encoding));
        }
        hits.sort_unstable_by_key(|hit| hit.line);
        let groups = || hits.chunk_by(|a, b| a.line == b.line);
        match source.decoded() {
            Lines::Visited(text) => {
                let text = text.with_cr_lines();
                for group in groups() {
                    let line = text.slice(text.line_range(group[0].line)).to_cow();
                    summarize(&line, group, &mut items, encoding);
                }
            }
            Lines::Read(bytes) => {
                let wanted = groups().map(|group| group[0].line).collect::<Vec<_>>();
                for (line, group) in lines_of(&bytes, &wanted).into_iter().zip(groups()) {
                    summarize(&line, group, &mut items, encoding);
                }
            }
        }
        Deferred::new(self.hits.iter().map(|(i, _)| *i).zip(items).collect())
    }
}

#[derive(Clone)]
enum Details {
    Server(Arc<Deferred<Vec<ServerFile>>>, PositionEncoding),
    Uses {
        files: Arc<UseFiles>,
        symbol: Arc<WholeSymbol>,
        listed: FxHashMap<PathBuf, FxHashSet<u32>>,
        first: usize,
    },
}

impl Details {
    fn read<'a>(&'a self, core: &'a AsyncCx, cancel: &'a CancelToken) -> Updates<'a> {
        match self {
            Self::Server(files, encoding) => stream::iter(0..files.len())
                .map(move |i| async move {
                    let path = &files[i].path;
                    let text = core.update(|cx| {
                        let ed = cx.editor();
                        let b = ed.buffers.visiting(path)?;
                        ed.flush(b);
                        ed.buffers.get(b).map(|b| b.text().clone())
                    })?;
                    let source = match text {
                        Some(text) => Lines::Visited(text),
                        None => {
                            match cancellable(cancel, core.services().vfs.read_max(path, SUMMARY_FILE_LIMIT))
                                .await?
                            {
                                Ok(bytes) => Lines::Read(bytes),
                                Err(_) => return Ok(Deferred::new(Vec::new())),
                            }
                        }
                    };
                    let files = Arc::clone(files);
                    let encoding = *encoding;
                    core.services()
                        .cpu
                        .run(Prio::Interactive, cancel.clone(), move |_| {
                            files[i].summaries(source, encoding)
                        })
                        .await
                        .map_err(CmdError::from)
                })
                .buffer_unordered(SUMMARY_BATCH)
                .boxed_local(),
            Self::Uses {
                files,
                symbol,
                listed,
                first,
            } => stream::once(async move {
                let found = symbol_index::symbol_uses(core, files, symbol, cancel).await?;
                if found.capped {
                    core.update(|cx| {
                        cx.editor()
                            .message(format!("Listing the first {} uses", symbol_index::MAX_USES))
                    })?;
                }
                let (listed, symbol, first) = (listed.clone(), symbol.clone(), *first);
                core.services()
                    .cpu
                    .run(Prio::Interactive, cancel.clone(), move |token| {
                        let items = use_items(found, &listed, &symbol, token)?;
                        Ok::<Update, CmdError>(Deferred::new((first..).zip(items).collect()))
                    })
                    .await?
            })
            .boxed_local(),
        }
    }
}

/// `wanted` must contain strictly increasing, zero-based line numbers.
fn lines_of(bytes: &[u8], wanted: &[u32]) -> Vec<Arc<str>> {
    let mut out = Vec::with_capacity(wanted.len());
    let mut rest = wanted.iter().copied().peekable();
    let lines = bytes
        .split(|&b| b == b'\n')
        .flat_map(|line| line.strip_suffix(b"\r").unwrap_or(line).split(|&b| b == b'\r'));
    for (n, line) in (0u32..).zip(lines) {
        let Some(&next) = rest.peek() else {
            break;
        };
        if n == next {
            out.push(Arc::from(String::from_utf8_lossy(line).as_ref()));
            rest.next();
        }
    }
    out.resize_with(wanted.len(), || Arc::from(""));
    out
}

fn place_point(ed: &mut Editor, view: ViewId, buffer: BufferId, at: LocPos) {
    ed.flush(buffer);
    let Some(text) = ed.buffers.get(buffer).map(|b| b.text()) else {
        return;
    };
    let pos = text.floor_char_boundary(ned_core::list::target::byte_of(text, at));
    let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == buffer) else {
        return;
    };
    let primary = v.sels.primary_index();
    v.sels.set(primary, Selection::at(pos));
    ned_core::view::view::recenter(ed, view);
}

#[derive(Clone, Copy, Default)]
struct Jump {
    other: bool,
    hint: Option<visit::ExtensionlessMode>,
}

impl Jump {
    fn prompt(self, title: &str) -> String {
        let window = if self.other { " (other window)" } else { "" };
        format!("{title}{window}: ")
    }
}

pub(crate) async fn jump(core: &AsyncCx, inv: &Invocation, target: &Target) -> CmdResult {
    jump_in(core, inv, target, Jump::default()).await
}

async fn jump_in(core: &AsyncCx, inv: &Invocation, target: &Target, jump: Jump) -> CmdResult {
    let Target::Location { file, at, .. } = target else {
        return Err(CmdError::user("Nothing here to go to"));
    };
    let start = origin(core, inv)?;
    let buffer = match file {
        FileRef::Path(path) => visit::find_existing_with_mode(core, path, jump.hint, &inv.cancel).await?,
        FileRef::Buffer(b) => *b,
    };
    let at = *at;
    check_origin(core, inv, start)?;
    core.update(|cx| {
        if cx.editor().buffers.get(buffer).is_none() {
            return Err(CmdError::user("The buffer was killed"));
        }
        links::link(cx.editor(), buffer, inv.buffer);
        let view = if jump.other {
            let params = DisplayParams {
                select: true,
                ..DisplayParams::PLAIN
            };
            display_buffer(cx, buffer, DisplayAction::Other, params)
                .ok_or_else(|| CmdError::user("No other window"))?
        } else {
            let ed = cx.editor();
            if ed.views.get(inv.view).is_some_and(|v| v.buffer != buffer) {
                ned_core::view::history::record(ed, inv.view);
                ed.show_buffer(inv.view, buffer)
            } else {
                inv.view
            }
        };
        place_point(cx.editor(), view, buffer, at);
        Ok(())
    })?
}

async fn go(core: &AsyncCx, inv: &Invocation, kind: LookupKind) -> CmdResult {
    let start = origin(core, inv)?;
    let jump = Jump {
        other: false,
        hint: file_at_point::header_mode(core, inv)?,
    };
    let places = find_items(core, inv.buffer, start.0, kind, &inv.cancel).await?;
    check_origin(core, inv, start)?;
    if places.items.is_empty() {
        return Err(CmdError::user(format!("No {} found", kind.noun())));
    }
    show_places(core, inv, places, jump, kind.title()).await
}

async fn show_places(core: &AsyncCx, inv: &Invocation, places: Places, jump: Jump, title: &str) -> CmdResult {
    if let [one] = places.items.as_slice() {
        return jump_in(core, inv, &one.target, jump).await;
    }
    progressive(core, inv, places.items, places.details, jump, title).await
}

async fn feed_locations(
    core: &AsyncCx,
    req: &SourceRequest,
    sink: CandidateSink,
    rows: Arc<Deferred<Vec<DefinitionItem>>>,
    details: &Details,
    dir: PathBuf,
) -> CmdResult {
    let names = Arc::new(core.read(|r| picker::buffer_names(r.editor()))?);
    let publish = move |batch: Option<Update>| {
        let (rows, names, dir, sink) = (rows.clone(), names.clone(), dir.clone(), sink.clone());
        core.services()
            .cpu
            .run(Prio::Interactive, req.cancel.clone(), move |cancel| {
                let mut candidates = Vec::new();
                let mut send = |i: usize, row: &DefinitionItem| -> CmdResult {
                    // Reuse the key so a late snippet replaces the location already in the picker.
                    candidates.push(picker::candidate(row, &dir, &names).with_key(i.to_string()));
                    if candidates.len() == BatchLimits::ITEMS.max_weight {
                        cancel.check()?;
                        sink.push_blocking(CandidateBatch(std::mem::take(&mut candidates)))
                            .map_err(|_| CmdError::Cancelled)?;
                    }
                    Ok(())
                };
                if let Some(batch) = batch {
                    for (i, row) in batch.iter() {
                        send(*i, row)?;
                    }
                } else {
                    for (i, row) in rows.iter().enumerate() {
                        send(i, row)?;
                    }
                }
                if !candidates.is_empty() {
                    sink.push_blocking(CandidateBatch(candidates))
                        .map_err(|_| CmdError::Cancelled)?;
                }
                Ok::<_, CmdError>(())
            })
    };
    publish(None).await??;
    let mut batches = details.read(core, &req.cancel);
    while let Some(update) = batches.next().await {
        publish(Some(update?)).await??;
    }
    Ok(())
}

async fn progressive(
    core: &AsyncCx,
    inv: &Invocation,
    initial: Deferred<Vec<DefinitionItem>>,
    details: Details,
    jump: Jump,
    title: &str,
) -> CmdResult {
    let dir = core.read(|r| list_dir(r.editor(), inv.buffer))?;
    if core.read(|r| picker::shows_picker(r.editor()))? {
        let rows = Arc::new(initial);
        let dir_for_source = dir.clone();
        let source = StreamingSource::new(
            "references",
            "Reading references…",
            Category::Location,
            move |req: SourceRequest, sink: CandidateSink, core: AsyncCx| {
                let (rows, details, dir) = (rows.clone(), details.clone(), dir_for_source.clone());
                async move {
                    if let Err(err) = feed_locations(&core, &req, sink, rows, &details, dir).await
                        && !req.cancel.is_cancelled()
                    {
                        let _ = core.update(|cx| cx.editor().report_error("references", &err));
                    }
                }
            },
        );
        let prompt = jump.prompt(title);
        if let Some(target) =
            picker::pick_source(core, Asker::of(inv), &prompt, &dir, Rc::new(source)).await?
        {
            jump_in(core, inv, &target, jump).await?;
        }
        return Ok(());
    }
    list_locations(core, inv, initial, Some(details), dir, jump).await
}

pub(crate) async fn present(
    core: &AsyncCx,
    inv: &Invocation,
    items: Vec<DefinitionItem>,
    title: &str,
) -> CmdResult {
    if let [one] = items.as_slice() {
        return jump(core, inv, &one.target).await;
    }
    offer_locations(core, inv, items, Jump::default(), title).await
}

async fn offer_locations(
    core: &AsyncCx,
    inv: &Invocation,
    items: Vec<DefinitionItem>,
    jump: Jump,
    title: &str,
) -> CmdResult {
    let dir = core.read(|r| list_dir(r.editor(), inv.buffer))?;
    let entries = Deferred::new(items);
    if core.read(|r| picker::shows_picker(r.editor()))? {
        let label = jump.prompt(title);
        return match picker::pick(core, Asker::of(inv), &label, &dir, entries).await? {
            Some(target) => jump_in(core, inv, &target, jump).await,
            None => Ok(()),
        };
    }
    list_locations(core, inv, entries, None, dir, jump).await
}

fn list_dir(ed: &Editor, b: BufferId) -> PathBuf {
    let dir = ed.buffers.get(b).map(|b| b.dir.clone()).unwrap_or_default();
    match ned_core::project::root::cached_root(ed, &dir) {
        Some(Some(root)) => root.dir,
        _ => dir,
    }
}

/// Groups rows in server order, so both the list and its snippet reads start with
/// the first file in the answer. Servers need not return contiguous file groups.
fn file_groups<K: Clone + Eq + std::hash::Hash, T>(rows: impl Iterator<Item = (K, T)>) -> Vec<(K, Vec<T>)> {
    let mut groups: Vec<(K, Vec<T>)> = Vec::new();
    let mut index = FxHashMap::default();
    for (file, row) in rows {
        let group = *index.entry(file.clone()).or_insert_with(|| {
            groups.push((file, Vec::new()));
            groups.len() - 1
        });
        groups[group].1.push(row);
    }
    groups
}

fn list_lines(items: &[DefinitionItem], dir: &Path) -> Listed {
    let line_of = |item: &DefinitionItem| match &item.target {
        Target::Location {
            at: LocPos::LineCol { line, .. } | LocPos::Server { line, .. },
            ..
        } => *line,
        _ => 0,
    };
    let width = items
        .iter()
        .map(|i| line_of(i).to_string().len())
        .max()
        .unwrap_or(1);
    let mut text = String::new();
    let mut out = Vec::with_capacity(items.len() * 2);
    let mut matches = Vec::new();
    let groups = file_groups(items.iter().filter_map(|item| match &item.target {
        Target::Location { file, .. } => Some((file, item)),
        _ => None,
    }));
    for (file, group) in groups {
        let start = text.len();
        let name = match file {
            FileRef::Path(path) => path.strip_prefix(dir).unwrap_or(path).display().to_string(),
            FileRef::Buffer(_) => String::from("(buffer)"),
        };
        text.push_str(&name);
        out.push((
            start..text.len(),
            Item::new(ItemKind::File).with_target(Target::Location {
                file: file.clone(),
                at: LocPos::Byte(0),
                end: None,
            }),
        ));
        text.push('\n');
        for item in group {
            let start = text.len();
            text.push_str(&format!("{:>width$}: ", line_of(item)));
            let at = text.len();
            text.push_str(&item.summary);
            matches.extend(
                item.matched
                    .iter()
                    .map(|m| at + m.start as usize..at + m.end as usize),
            );
            out.push((
                start..text.len(),
                Item::new(ItemKind::Match).with_target(item.target.clone()),
            ));
            text.push('\n');
        }
    }
    Listed {
        text,
        items: out,
        matches,
    }
}

struct Listed {
    text: String,
    items: Vec<(Range<Pos>, Item)>,
    matches: Vec<Range<Pos>>,
}

struct ReadyList {
    change: PreparedChange,
    rows: PreparedItems,
    locations: Option<PreparedLocations>,
    slots: ItemSlots,
    highlights: PreparedHighlights,
    first: Pos,
}

/// Only grep can add targets. Server snippets fill in the original rows.
fn prepare_list(
    before: &Text,
    version: ned_base::Version,
    slots: ItemSlots,
    items: &[DefinitionItem],
    dir: &Path,
    face: FaceId,
    previous: Option<usize>,
) -> ReadyList {
    let Listed {
        text,
        items: placed,
        matches,
    } = list_lines(items, dir);
    let first = placed
        .iter()
        .find(|(_, item)| item.kind == ItemKind::Match)
        .map_or(0, |(range, _)| range.start);
    let grown = previous.is_some_and(|count| items.len() > count);
    let edits = if grown {
        crate::format::minimal_change(before, &text)
    } else {
        let mut edit = ned_text::ChangeSet::builder(before.len());
        edit.replace(0..before.len(), &text);
        edit.build()
    };
    let locations = (previous != Some(items.len())).then(|| PreparedLocations::new(&placed));
    let (rows, slots) = PreparedItems::build(slots, placed);
    ReadyList {
        change: PreparedChange::from_edits(before, version, edits),
        locations,
        rows,
        slots,
        highlights: PreparedHighlights::new(matches, face),
        first,
    }
}

fn search_positions(ready: &mut ReadyList, files: &UseFiles) {
    if let Some(locations) = &mut ready.locations {
        locations.searched(|file| match file {
            FileRef::Path(path) => files.original(path),
            FileRef::Buffer(_) => None,
        });
    }
}

async fn list_locations(
    core: &AsyncCx,
    inv: &Invocation,
    initial: Deferred<Vec<DefinitionItem>>,
    details: Option<Details>,
    dir: PathBuf,
    jump: Jump,
) -> CmdResult {
    let start = origin(core, inv)?;
    let _activity = core
        .update(|cx| attach::RequestActivity::begin(cx, format!("Preparing {} locations", initial.len())))?;
    let list = core.update(|cx| references_buffer(cx, &dir))??;
    ned_core::list::provider::run(core, list, |generation| async move {
        let (reading, cancel, replacing) = core
            .update(|cx| {
                let ed = cx.editor();
                let cancel = ned_core::list::provider::token(ed, list, generation)?;
                ed.flush(list);
                let replacing = !ed.buffers.get(list)?.items.is_empty();
                let reading =
                    ned_core::list::provider::Reading::start(cx, list, generation, "References", |_| {});
                Some((reading, cancel, replacing))
            })?
            .ok_or(CmdError::Cancelled)?;
        let mut items = initial;
        let mut batches = details
            .as_ref()
            .map(|d| d.read(core, &cancel))
            .unwrap_or_else(|| stream::empty().boxed_local())
            .ready_chunks(16);
        // A refresh leaves a usable list in place until the replacement is ready.
        // On first use, publish all known targets before waiting for any files.
        let mut updates = Vec::new();
        if replacing {
            while let Some(batch) = batches.next().await {
                updates.extend(batch);
            }
        }
        let mut previous = None;
        loop {
            let show = previous.is_none();
            let (before, version, slots, face) = core
                .update(|cx| {
                    let ed = cx.editor();
                    ed.flush(list);
                    let b = ed.buffers.get(list)?;
                    let slots = b
                        .ext
                        .get::<Deferred<ItemSlots>>()
                        .map(|s| (**s).clone())
                        .unwrap_or_default();
                    Some((b.text().clone(), b.version(), slots, ensure_face(ed, MATCH_FACE)))
                })?
                .ok_or(CmdError::Cancelled)?;
            let made = dir.clone();
            let searched = match &details {
                Some(Details::Uses { files, .. }) => Some(Arc::clone(files)),
                _ => None,
            };
            let (rows, ready) = core
                .services()
                .cpu
                .run(Prio::Interactive, cancel.clone(), move |_| {
                    let items = update_rows(items, updates)?;
                    let mut list = prepare_list(&before, version, slots, &items, &made, face, previous);
                    if let Some(files) = searched {
                        search_positions(&mut list, &files);
                    }
                    Ok::<_, CmdError>((items, Deferred::new(list)))
                })
                .await??;
            if show {
                check_origin(core, inv, start)?;
            }
            previous = Some(rows.len());
            core.update(|cx| show_list(cx, list, ready, &dir, show.then_some(inv), jump))??;
            let Some(batch) = batches.next().await else {
                reading.finish();
                return Ok(());
            };
            items = rows;
            updates = batch;
        }
    })
    .await
}

fn references_buffer(cx: &mut Cx<'_>, dir: &Path) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let list = match ed.buffers.find(KIND, BUFFER) {
        Some(list) => list,
        None => {
            let list = ed.create_buffer(BufferSpec {
                history: HistoryPolicy::None,
                ..BufferSpec::new(BUFFER, BufferKind::Special)
                    .tool(KIND)
                    .in_dir(dir.to_path_buf())
            });
            if let Some(buffer) = ed.buffers.get_mut(list) {
                buffer.items.set_locus(true);
            }
            let mode = ned_core::mode::named(cx.editor(), MODE)
                .ok_or_else(|| CmdError::user("The results mode is not defined"))?;
            activate::set_major(cx, list, mode).map_err(|e| CmdError::user(e.to_string()))?;
            list
        }
    };
    Ok(list)
}

fn show_list(
    cx: &mut Cx<'_>,
    list: BufferId,
    ready: Deferred<ReadyList>,
    dir: &Path,
    show: Option<&Invocation>,
    jump: Jump,
) -> CmdResult {
    let ed = cx.editor();
    ed.flush(list);
    if ed
        .buffers
        .get(list)
        .is_none_or(|b| b.version() != ready.change.base)
    {
        return Err(CmdError::Cancelled);
    }
    let mut selections = Vec::new();
    // Snippets can replace every line without moving a single row. Keep selections by line.
    let before = ed.buffers.get(list).ok_or(CmdError::Cancelled)?.text();
    if show.is_none() && before.line_count() == ready.change.result.line_count() {
        let map = |at| {
            let (line, col) = before.to_line_col(at, ColumnUnit::Byte);
            ready.change.result.from_line_col(line, col, ColumnUnit::Byte)
        };
        for (id, view) in ed.views.iter().filter(|(_, v)| v.buffer == list) {
            let mut sels = view.sels.clone();
            sels.update(|_, selection| {
                selection.head = map(selection.head);
                selection.mark = selection.mark.map(map);
            });
            selections.push((id, sels));
        }
    }
    let ns = ned_core::decor::namespace(ed, NAMESPACE);
    let mut tx = cx
        .edit_with(list, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(|e| CmdError::user(e.to_string()))?;
    let ReadyList {
        change,
        locations,
        rows,
        slots,
        highlights,
        first,
    } = ready.into_inner();
    if let Err(err) = tx.apply_prepared(change) {
        ned_base::defer_drop((rows, slots, highlights, locations));
        return Err(err.on_stale(|| CmdError::Cancelled));
    }
    // Remove the old ranges before flush maps them all through a full replacement.
    let ed = cx.editor();
    if let Some(buffer) = ed.buffers.get_mut(list) {
        buffer.items.retire();
        buffer.derived().decor.replace(ns, None, Vec::new());
    }
    // The lines' text can be ready before this command yields. Its render needs the new version.
    commit_buffer(cx, list);
    let ed = cx.editor();
    if let Some(buffer) = ed.buffers.get_mut(list) {
        buffer.dir = dir.to_path_buf();
        if let Some(inv) = show {
            buffer.ext.insert(ExistingFiles {
                hint: jump.hint,
                keep: jump.other.then_some(inv.view),
            });
        }
        buffer.items.install(rows);
        buffer.derived().decor.install_highlights(ns, highlights);
        buffer.ext.insert(Deferred::new(slots));
        PreparedLocations::install(buffer, show.is_some(), locations);
    }
    let Some(inv) = show else {
        for (id, sels) in selections {
            if let Some(view) = ed.views.get_mut(id) {
                view.sels = sels;
            }
        }
        return Ok(());
    };
    // A previous visit can leave the caller in the popup the list would replace.
    let view = if jump.other {
        display_unselected(
            cx,
            inv.view,
            list,
            DisplayAction::BottomPopup,
            DisplayParams::POPUP,
        )
    } else {
        display_buffer(cx, list, DisplayAction::BottomPopup, DisplayParams::POPUP)
    }
    .ok_or_else(|| CmdError::user("No window to show the references in"))?;
    let ed = cx.editor();
    if jump.other {
        let _ = ned_core::view::ops::select(ed, view);
    }
    let lookup = LookupList::shown(ed, inv, view);
    if let Some(buffer) = ed.buffers.get_mut(list) {
        buffer.items.behavior = Some(Rc::new(DefinitionsBehavior(lookup)));
    }
    if let Some(v) = ed.views.get_mut(view) {
        v.sels = SelectionSet::new(first);
    }
    Ok(())
}

struct DefinitionsBehavior(Option<LookupList>);

impl ListBehavior for DefinitionsBehavior {
    fn visit(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        let lookup = self.0;
        Box::pin(async move {
            let _activity =
                cx.update(|cx| attach::RequestActivity::begin(cx, "Visiting reference".into()))?;
            visit_target(&cx, buf, item, how).await?;
            if how != Visit::Preview
                && let Some(lookup) = lookup
                && cx.invocation().as_ref().is_none_or(jumps::records_navigation)
            {
                cx.update(|cx| {
                    let ed = cx.editor();
                    if let Some(dest) = ned_core::list::target::selected_window(ed) {
                        lookup.visited(ed, dest);
                    }
                })?;
            }
            Ok(())
        })
    }

    fn skip(&self, item: &Item) -> bool {
        item.kind == ItemKind::File
    }
}

pub(crate) async fn show_document(
    core: &AsyncCx,
    params: ShowDocumentParams,
    encoding: Option<ned_lsp::PositionEncoding>,
) -> bool {
    let Some(path) = Uri::from(&params.uri).to_file_path() else {
        return false;
    };
    let Ok(Some(view)) = core.read(|r| ned_core::list::target::selected_window(r.editor())) else {
        return false;
    };
    let Ok(buffer) = visit::find(core, view, &path, &CancelToken::detached()).await else {
        return false;
    };
    if let Some(range) = params.selection {
        let at = attach::loc_pos(range.start, encoding.unwrap_or_default());
        let _ = core.update(|cx| place_point(cx.editor(), view, buffer, at));
    }
    true
}

fn served(core: &AsyncCx, buffer: BufferId) -> Result<bool, CmdError> {
    Ok(core.read(|r| {
        attach::server_for(r.editor(), buffer).is_some_and(|s| {
            matches!(
                s.phase(),
                ned_lsp::ServerPhase::Running
                    | ned_lsp::ServerPhase::Starting
                    | ned_lsp::ServerPhase::Initializing
            )
        }) || attach::looking_up(r.editor(), buffer)
    })?)
}

enum Answer {
    Found(Places),
    Missing,
    /// After a timeout, the index fallback should avoid asking the same server again.
    Busy {
        reason: String,
        _notice: WorkNotice,
    },
}

pub(crate) type JumpOrigin = (Pos, ned_base::Version);

/// A reply belongs to the invoking window, position and text, even after the input gate opens.
pub(crate) fn origin(core: &AsyncCx, inv: &Invocation) -> Result<JumpOrigin, CmdError> {
    inv.cancel.check()?;
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let view = ed.views.get(inv.view)?;
        let buffer = ed.buffers.get(inv.buffer)?;
        (view.buffer == inv.buffer && ned_core::list::target::selected_window(ed) == Some(inv.view))
            .then(|| (view.sels.primary().head, buffer.version()))
    })?
    .ok_or(CmdError::Cancelled)
}

pub(crate) fn check_origin(core: &AsyncCx, inv: &Invocation, start: JumpOrigin) -> CmdResult {
    if origin(core, inv)? != start {
        return Err(CmdError::Cancelled);
    }
    Ok(())
}

async fn from_server(
    core: &AsyncCx,
    inv: &Invocation,
    start: JumpOrigin,
    kind: LookupKind,
) -> Result<Answer, CmdError> {
    if !served(core, inv.buffer)? {
        return Ok(Answer::Missing);
    }
    let reply = find_items(core, inv.buffer, start.0, kind, &inv.cancel).await;
    check_origin(core, inv, start)?;
    match reply {
        Ok(places) if !places.items.is_empty() => Ok(Answer::Found(places)),
        Ok(_) => Ok(Answer::Missing),
        Err(LookupError::Failed(err @ (CmdError::Cancelled | CmdError::Quit))) => Err(err),
        Err(LookupError::Failed(CmdError::Failed {
            kind: ned_base::ErrorKind::Timeout,
            ..
        })) => {
            let busy = core.update(|cx| {
                let ed = cx.editor();
                let server = attach::server_for(ed, inv.buffer);
                let name = server
                    .as_ref()
                    .map(|s| s.name())
                    .or_else(|| attach::lookup_for(ed, inv.buffer)?.name())
                    .unwrap_or("Language server");
                let reason = format!("{name} is busy");
                let notice = WorkNotice::say(cx, &format!("{reason}. Looking in the symbol index…"));
                Answer::Busy {
                    reason,
                    _notice: notice,
                }
            })?;
            Ok(busy)
        }
        Err(LookupError::Failed(err)) => {
            core.update(|cx| cx.editor().message(format!("[lsp] {}: {err}", kind.noun())))?;
            Ok(Answer::Missing)
        }
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn constituent(table: &SyntaxTable, c: char) -> bool {
    matches!(table.get(c).class(), Class::Word | Class::Symbol)
}

/// Grep needs the same symbol boundaries as point, or it can match `foo` inside Lisp's `foo-bar`.
fn symbol_chars(table: &SyntaxTable) -> String {
    (b'!'..=b'~')
        .map(char::from)
        .filter(|&c| !c.is_ascii_alphanumeric() && constituent(table, c))
        .collect()
}

fn symbol_at(text: &Text, pos: Pos, table: &SyntaxTable) -> Option<String> {
    let file_at_point::Around { text: shown, col, .. } = file_at_point::around(text, pos);
    let symbol = &shown[run_at(&shown, col, |c| constituent(table, c))];
    let number =
        symbol.starts_with(|c: char| c.is_ascii_digit()) && symbol.chars().all(char::is_alphanumeric);
    (!symbol.is_empty() && !number).then(|| symbol.to_owned())
}

struct PointSymbol {
    name: String,
    whole: WholeSymbol,
}

fn symbol_at_point(core: &AsyncCx, inv: &Invocation) -> Result<PointSymbol, CmdError> {
    let found = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let view = ed.views.get(inv.view)?;
        let buffer = ed.buffers.get(view.buffer)?;
        let language = language_def(ed, view.buffer);
        let table = language
            .as_deref()
            .map_or(&LangSyntax::plain().syntax.table, |def| &def.syntax.syntax.table);
        let name = symbol_at(buffer.text(), view.sels.primary().head, table)?;
        Some((name, symbol_chars(table)))
    })?;
    let (name, extra) = found.ok_or_else(|| CmdError::user("No symbol at point"))?;
    let whole = WholeSymbol::new(&name, &extra)?;
    Ok(PointSymbol { name, whole })
}

/// Include open files of the same mode outside the project if linked or under `external_roots`.
fn joined_files(ed: &Editor, b: BufferId) -> Vec<PathBuf> {
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let Some(root) = ned_core::project::root::cached_root(ed, &buffer.dir).flatten() else {
        return Vec::new();
    };
    Members::of(ed, &root.dir)
        .joined(buffer.major)
        .into_iter()
        .filter_map(|(id, _)| Some(ed.buffers.get(id)?.file.as_ref()?.path.clone()))
        .collect()
}

fn in_roots(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

/// Moves the visible matches from line columns to bytes of the summary.
fn marked(spans: &[Range<usize>], shown: Range<usize>) -> SmallVec<[Range<u32>; 2]> {
    spans
        .iter()
        .filter(|r| shown.start <= r.start && r.end <= shown.end)
        .map(|r| (r.start - shown.start) as u32..(r.end - shown.start) as u32)
        .collect()
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Defined {
    Buffer(BufferId),
    File(Arc<Path>),
}

impl Defined {
    fn resolve(self, ed: &mut Editor, snapshots: Option<&UseFiles>) -> Option<(FileRef, Option<Text>)> {
        let snapshot = |path: &Path| snapshots.and_then(|s| s.text(path)).cloned();
        match self {
            Self::Buffer(buffer) => {
                ed.flush(buffer);
                let b = ed.buffers.get(buffer)?;
                let Some(file) = &b.file else {
                    return Some((FileRef::Buffer(buffer), Some(b.text().clone())));
                };
                let text = snapshot(&file.path).unwrap_or_else(|| b.text().clone());
                Some((FileRef::Path(file.path.clone()), Some(text)))
            }
            Self::File(path) => Some((FileRef::Path(path.to_path_buf()), snapshot(&path))),
        }
    }
}

/// Only the line becomes one-based in the jump target. The column stays a byte offset.
fn located(
    file: FileRef,
    line: u32,
    col: u32,
    summary: Arc<str>,
    matched: SmallVec<[Range<u32>; 2]>,
) -> DefinitionItem {
    DefinitionItem {
        target: Target::Location {
            file,
            at: LocPos::LineCol {
                line: line + 1,
                col,
                unit: ColumnUnit::Byte,
            },
            end: None,
        },
        summary,
        matched,
    }
}

/// Read each line once. Nearby definitions share the same text and match scan.
fn symbol_lines(
    out: &mut Vec<DefinitionItem>,
    file: &FileRef,
    text: &Text,
    positions: Vec<Pos>,
    whole: &WholeSymbol,
    cancel: &CancelToken,
) -> CmdResult {
    let hits: Vec<_> = positions
        .into_iter()
        .map(|pos| text.to_line_col(pos, ColumnUnit::Byte))
        .collect();
    for group in hits.chunk_by(|a, b| a.0 == b.0) {
        let line = group[0].0;
        let range = text.line_range(line);
        let source = text.slice(range.clone()).to_cow();
        let trimmed = source.trim();
        let lead = source.len() - source.trim_start().len();
        let base = range.start + lead;
        let boundary = |p| text.floor_char_boundary(base + p) - base;
        let mut last = None;
        for &(_, col) in group {
            cancel.check()?;
            let start = (col as usize).saturating_sub(lead).min(trimmed.len());
            let shown = if group.len() == 1 {
                0..trimmed.len()
            } else {
                let window = excerpt(trimmed.len(), start, boundary);
                if start + whole.name().len() <= window.end {
                    window
                } else {
                    let width = SUMMARY_BYTES.max(whole.name().len());
                    boundary(start)..boundary((start + width).min(trimmed.len()))
                }
            };
            let (summary, matched) = if last.as_ref() == Some(&shown)
                && let Some(row) = out.last()
            {
                (Arc::clone(&row.summary), row.matched.clone())
            } else {
                last = Some(shown.clone());
                let summary = Arc::from(&trimmed[shown.clone()]);
                let spans = whole.spans_in(trimmed.as_bytes(), shown.clone());
                (summary, marked(&spans, shown))
            };
            out.push(located(file.clone(), line, col, summary, matched));
        }
    }
    Ok(())
}

async fn symbol_items(
    core: &AsyncCx,
    symbols: Vec<Symbol>,
    snapshots: Option<&UseFiles>,
    whole: &WholeSymbol,
    cancel: &CancelToken,
) -> Result<Vec<DefinitionItem>, CmdError> {
    let Some(first) = symbols.first() else {
        return Ok(Vec::new());
    };
    let name = Arc::clone(&first.name);
    let count = symbols.len();
    let group = move || {
        file_groups(symbols.into_iter().map(|symbol| match symbol.at {
            SymbolAt::Buffer { buffer, pos } => (Defined::Buffer(buffer), pos),
            SymbolAt::File { path, pos } => (Defined::File(path), pos),
        }))
    };
    let pool = &core.services().cpu;
    let groups = if count <= SUMMARY_BATCH {
        group()
    } else {
        pool.run(Prio::Interactive, cancel.clone(), move |_| group())
            .await?
    };
    let mut groups = Deferred::new(groups.into_iter());
    let mut out = Deferred::new(Vec::with_capacity(count));
    let vfs = &core.services().vfs;
    while groups.len() > 0 {
        cancel.check()?;
        let batch = core.update(|cx| {
            groups
                .by_ref()
                .take(SUMMARY_BATCH)
                .filter_map(|(source, positions)| {
                    let (file, text) = source.resolve(cx.editor(), snapshots)?;
                    Some((file, text, positions))
                })
                .collect::<Vec<_>>()
        })?;
        let reads = batch.into_iter().map(|(file, text, positions)| async move {
            let source = match (text, &file) {
                (Some(text), _) => Some(Lines::Visited(text)),
                (None, FileRef::Path(path)) => {
                    vfs.read_max(path, SUMMARY_FILE_LIMIT).await.ok().map(Lines::Read)
                }
                (None, FileRef::Buffer(_)) => None,
            };
            (file, source, positions)
        });
        let read = cancellable(cancel, futures_util::future::join_all(reads)).await?;
        let (whole, name) = (whole.clone(), Arc::clone(&name));
        out = pool
            .run(Prio::Interactive, cancel.clone(), move |token| {
                for (file, source, positions) in read {
                    let text = source.and_then(|lines| match lines {
                        Lines::Visited(text) => Some(text),
                        Lines::Read(bytes) => ned_core::files::encoding::decode(&bytes)
                            .ok()
                            .map(|(text, _)| text),
                    });
                    if let Some(text) = text {
                        symbol_lines(&mut out, &file, &text, positions, &whole, token)?;
                    } else {
                        out.extend(positions.into_iter().map(|pos| DefinitionItem {
                            target: Target::Location {
                                file: file.clone(),
                                at: LocPos::Byte(pos),
                                end: None,
                            },
                            summary: Arc::clone(&name),
                            matched: SmallVec::new(),
                        }));
                    }
                }
                Ok::<_, CmdError>(out)
            })
            .await??;
    }
    Ok(out.into_inner())
}

/// A bare file name can also be a symbol. Try the index first when the names match.
async fn define(core: &AsyncCx, inv: &Invocation, other: bool) -> CmdResult {
    if let Some(url) = file_at_point::url_at_point(core, inv)? {
        if let Some((path, hint)) = file_at_point::confirm(core, inv, AtPoint::Url(url)).await? {
            visit_file(core, inv, &path, Jump { other, hint }).await?;
        }
        return Ok(());
    }
    let start = origin(core, inv)?;
    let jump = Jump {
        other,
        hint: file_at_point::header_mode(core, inv)?,
    };
    let busy = match from_server(core, inv, start, LookupKind::Definition).await? {
        Answer::Found(places) => {
            return show_places(core, inv, places, jump, LookupKind::Definition.title()).await;
        }
        Answer::Busy { reason, .. } => Some(reason),
        Answer::Missing => None,
    };
    let _activity = core.update(|cx| {
        let prefix = busy.as_ref().map(|s| format!("{s}. ")).unwrap_or_default();
        attach::RequestActivity::begin(cx, format!("{prefix}Looking for a definition at point"))
    })?;
    let at = symbol_at_point(core, inv);
    let file = cancellable(&inv.cancel, file_at_point::at_point(core, inv)).await??;
    check_origin(core, inv, start)?;
    if let Ok(at) = &at
        && file
            .as_ref()
            .is_none_or(|file| file.bare_name() == Some(at.name.as_str()))
        && jump_from_index(core, inv, start, at, jump, busy.as_deref()).await?
    {
        return Ok(());
    }
    if let Some(found) = file {
        if let Some((path, hint)) = file_at_point::confirm(core, inv, found).await? {
            visit_file(core, inv, &path, Jump { other, hint }).await?;
        }
        return Ok(());
    }
    let why = busy.map(|s| format!("{s}. ")).unwrap_or_default();
    Err(CmdError::user(format!(
        "{why}No definitions found for: {}",
        at?.name
    )))
}

async fn jump_from_index(
    core: &AsyncCx,
    inv: &Invocation,
    start: JumpOrigin,
    at: &PointSymbol,
    jump: Jump,
    busy: Option<&str>,
) -> Result<bool, CmdError> {
    let prefix = busy.map(|s| format!("{s}. ")).unwrap_or_default();
    let ask_feeder = busy.is_none() && served(core, inv.buffer)?;
    let found =
        crate::symbols::project_definitions(core, inv.buffer, &at.name, ask_feeder, &inv.cancel).await?;
    check_origin(core, inv, start)?;
    match found.as_slice() {
        [] => return Ok(false),
        [one] => {
            let target = ned_complete::pickers::symbols::target(one);
            jump_in(core, inv, &target, jump).await?;
            core.update(|cx| {
                cx.editor()
                    .message(format!("{prefix}Definition of {} from the index", at.name))
            })?;
        }
        _ => {
            let items = symbol_items(core, found.into_inner(), None, &at.whole, &inv.cancel).await?;
            check_origin(core, inv, start)?;
            core.update(|cx| {
                cx.editor()
                    .message(format!("{prefix}Definitions of {} from the index", at.name))
            })?;
            offer_locations(core, inv, items, jump, "Definitions from the index").await?;
        }
    }
    Ok(true)
}

async fn visit_file(core: &AsyncCx, inv: &Invocation, path: &Path, jump: Jump) -> CmdResult {
    if !jump.other {
        return file_at_point::visit_here(core, inv, path, jump.hint).await;
    }
    let (path, location) = ned_core::files::location::resolve(core, path, &inv.cancel).await?;
    let buffer = visit::find_noselect_with_mode(core, path, jump.hint, &inv.cancel).await?;
    if location.is_some() {
        visit::wait_loaded(core, buffer, &inv.cancel).await?;
    }
    core.update(|cx| {
        links::link(cx.editor(), buffer, inv.buffer);
        let params = DisplayParams {
            select: true,
            ..DisplayParams::PLAIN
        };
        display_buffer(cx, buffer, DisplayAction::Other, params)
            .map(|view| {
                if let Some(location) = location {
                    ned_core::files::location::apply(location, cx.editor(), view, buffer);
                }
            })
            .ok_or_else(|| CmdError::user("No other window"))
    })?
}

/// Without server results, list indexed definitions first, then grep for whole-symbol uses.
async fn refer(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let start = origin(core, inv)?;
    let title = LookupKind::References.title();
    let reply = from_server(core, inv, start, LookupKind::References).await?;
    if let Answer::Found(places) = reply {
        return show_places(core, inv, places, Jump::default(), title).await;
    }
    let at = symbol_at_point(core, inv)?;
    let (index, roots, buffers) = core.read(|r| {
        let ed = r.editor();
        let mut roots = vec![list_dir(ed, inv.buffer)];
        roots.extend(joined_files(ed, inv.buffer));
        let buffers: FxHashSet<_> = ed
            .buffers
            .iter()
            .filter_map(|(id, b)| {
                let inside = b.file.as_ref().is_some_and(|f| in_roots(&f.path, &roots));
                (id == inv.buffer || inside).then_some(id)
            })
            .collect();
        (SymbolIndex::of(ed), roots, buffers)
    })?;
    let ask_feeder = !matches!(reply, Answer::Busy { .. });
    symbol_index::refresh_lookup(core, inv.buffer, buffers.iter().copied(), ask_feeder).await?;
    let name = at.name.clone();
    let (roots, found) = core
        .services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |_| {
            let mut found = index.definitions(&name);
            found.retain(|symbol| match &symbol.at {
                SymbolAt::File { path, .. } => in_roots(path, &roots),
                SymbolAt::Buffer { buffer, .. } => buffers.contains(buffer),
            });
            (roots, found)
        })
        .await?;
    let files = core.update(|cx| Arc::new(UseFiles::snapshot(cx.editor(), roots)))?;
    let mut items = symbol_items(core, found, Some(&files), &at.whole, &inv.cancel).await?;
    let mut listed: FxHashMap<PathBuf, FxHashSet<u32>> = FxHashMap::default();
    for (path, line) in items.iter().filter_map(path_line) {
        listed.entry(path.to_path_buf()).or_default().insert(line);
    }
    if !items.is_empty() {
        check_origin(core, inv, start)?;
        let first = items.len();
        return progressive(
            core,
            inv,
            Deferred::new(items),
            Details::Uses {
                files,
                listed,
                symbol: Arc::new(at.whole),
                first,
            },
            Jump::default(),
            title,
        )
        .await;
    }
    let found = symbol_index::symbol_uses(core, &files, &at.whole, &inv.cancel).await?;
    let capped = found.capped;
    let pool = core.services().cpu.clone();
    let whole = at.whole;
    let uses = pool
        .run(Prio::Interactive, inv.cancel.clone(), move |token| {
            use_items(found, &listed, &whole, token)
        })
        .await??;
    check_origin(core, inv, start)?;
    let name = at.name;
    items.extend(uses);
    if items.is_empty() {
        return Err(CmdError::user(format!("No references found for: {name}")));
    }
    if capped {
        core.update(|cx| {
            cx.editor().message(format!(
                "Listing the first {} uses of {name}",
                symbol_index::MAX_USES
            ));
        })?;
    }
    present(core, inv, items, title).await
}

fn use_items(
    found: Uses,
    listed: &FxHashMap<PathBuf, FxHashSet<u32>>,
    symbol: &WholeSymbol,
    cancel: &CancelToken,
) -> Result<Vec<DefinitionItem>, CmdError> {
    let items: Vec<_> = found
        .hits
        .into_iter()
        .take_while(|_| !cancel.is_cancelled())
        .filter_map(|hit| {
            let line = u32::try_from(hit.line_number.saturating_sub(1)).unwrap_or(u32::MAX);
            if listed.get(&*hit.path).is_some_and(|lines| lines.contains(&line)) {
                return None;
            }
            let spans = symbol.spans_in(&hit.line, hit.shown.clone());
            let text = String::from_utf8_lossy(&hit.line[hit.shown.clone()]);
            let summary = text.trim();
            let first = spans.first().map_or(hit.shown.start, |m| m.start);
            let col = u32::try_from(hit.offset + first).unwrap_or(u32::MAX);
            let start = hit.shown.start + (text.len() - text.trim_start().len());
            let matched = marked(&spans, start..start + summary.len());
            let file = FileRef::Path(hit.path.to_path_buf());
            Some(located(file, line, col, Arc::from(summary), matched))
        })
        .collect();
    // A partial search with only definition lines cannot rule out other references.
    if items.is_empty()
        && let Some(note) = found.incomplete
    {
        return Err(CmdError::Reported(note.into()));
    }
    Ok(items)
}

fn path_line(item: &DefinitionItem) -> Option<(&Path, u32)> {
    match &item.target {
        Target::Location {
            file: FileRef::Path(path),
            at: LocPos::LineCol { line, .. } | LocPos::Server { line, .. },
            ..
        } => Some((path.as_path(), line.saturating_sub(1))),
        _ => None,
    }
}

fn definition(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { define(&core, &inv, false).await })
}

fn definition_other_window(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { define(&core, &inv, true).await })
}

fn references(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { refer(&core, &inv).await })
}

fn implementation(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { go(&core, &inv, LookupKind::Implementation).await })
}

fn type_definition(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { go(&core, &inv, LookupKind::TypeDefinition).await })
}

fn declaration(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { go(&core, &inv, LookupKind::Declaration).await })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    ensure_face(reg.editor(), MATCH_FACE);
    type Run = fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>;
    let lookups: [(&str, &str, Run); 6] = [
        (
            "symbol.definition",
            "Go to the definition of the symbol at point.\n\n\
             When the language server gives no location, look up the exact name in the current project's part of the symbol index, \
             including files added by \\[index.files]. \
             Jump to a single match or list the matches, with the current file first and its directory next.\n\
             When a file name is offered, its prompt accepts `PATH:N`, `PATH:N:C` and `PATH:N-M`.",
            definition,
        ),
        (
            "symbol.definition_other_window",
            "Show the definition of the symbol at point in another window.\n\
             When a file name is offered, its prompt accepts `PATH:N`, `PATH:N:C` and `PATH:N-M`.",
            definition_other_window,
        ),
        (
            "symbol.references",
            "List the references to the symbol at point.",
            references,
        ),
        (
            "symbol.implementation",
            "Go to the implementations of the symbol at point.",
            implementation,
        ),
        (
            "symbol.type_definition",
            "Go to the type definition of the symbol at point.",
            type_definition,
        ),
        (
            "symbol.declaration",
            "Go to the declaration of the symbol at point.",
            declaration,
        ),
    ];
    for (name, doc, run) in lookups {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_base::ColumnUnit;
    use ned_core::command::{InvokeOrigin, Prefix};
    use ned_lsp::lsp_types::Position;

    use super::*;

    fn invocation(cx: &mut Cx<'_>) -> Invocation {
        let ed = cx.editor();
        let frame = ed.focused_frame().unwrap();
        let view = ed.focused_view(frame).unwrap();
        Invocation {
            id: Default::default(),
            command: ned_base::CommandId(0),
            frame,
            view,
            buffer: ed.views[view].buffer,
            prompt: None,
            prefix: Prefix::None,
            keys: ned_display::KeySeq::Keys(Default::default()),
            origin: InvokeOrigin::Key,
            last: None,
            shift_translated: false,
            cancel: CancelToken::detached(),
            press: None,
            typed: true,
        }
    }

    fn item(path: &str, line: u32, summary: &str) -> DefinitionItem {
        DefinitionItem {
            target: Target::Location {
                file: FileRef::Path(PathBuf::from(path)),
                at: LocPos::LineCol {
                    line,
                    col: 0,
                    unit: ColumnUnit::Utf16,
                },
                end: None,
            },
            summary: Arc::from(summary),
            matched: SmallVec::new(),
        }
    }

    #[test]
    fn previews_read_a_marked_file_in_its_encoding() {
        let text = "// top\nlet 😀 = foo;\n";
        let utf16 = |unit: fn(u16) -> [u8; 2]| -> Vec<u8> {
            std::iter::once(0xFEFF)
                .chain(text.encode_utf16())
                .flat_map(unit)
                .collect()
        };
        let preview = |bytes: Vec<u8>, line: u32, cols: std::ops::Range<u32>| {
            let range = lsp_types::Range::new(Position::new(line, cols.start), Position::new(line, cols.end));
            let file = ServerFile {
                path: PathBuf::from("/p/a.rs"),
                hits: vec![(0, range)],
            };
            let items = file
                .summaries(Lines::Read(Bytes::from(bytes)), PositionEncoding::Utf16)
                .into_inner();
            let (_, item) = items.into_iter().next().expect("the row");
            let matched = item.matched[0].clone();
            let word = item.summary[matched.start as usize..matched.end as usize].to_owned();
            (item.summary.to_string(), word)
        };
        let shown = ("let 😀 = foo;".to_owned(), "foo".to_owned());
        assert_eq!(preview(text.into(), 1, 9..12), shown);
        assert_eq!(
            preview(text.replacen('\n', "\r", 1).into_bytes(), 1, 9..12),
            shown
        );
        assert_eq!(preview(utf16(u16::to_le_bytes), 1, 9..12), shown);
        assert_eq!(preview(utf16(u16::to_be_bytes), 1, 9..12), shown);
        let marked = [b"\xEF\xBB\xBF", text.as_bytes()].concat();
        assert_eq!(preview(marked, 0, 3..6), ("// top".to_owned(), "top".to_owned()));
    }

    fn render_list(
        cx: &mut Cx<'_>,
        list: BufferId,
        dir: &Path,
        items: &[DefinitionItem],
        previous: &mut Option<usize>,
        files: Option<&UseFiles>,
    ) -> ItemKey {
        let inv = invocation(cx);
        let show = previous.is_none().then_some(&inv);
        let ed = cx.editor();
        ed.flush(list);
        let face = ensure_face(ed, MATCH_FACE);
        let b = ed.buffers.get(list).unwrap();
        let slots = b
            .ext
            .get::<Deferred<ItemSlots>>()
            .map(|s| (**s).clone())
            .unwrap_or_default();
        let mut ready = prepare_list(b.text(), b.version(), slots, items, dir, face, *previous);
        if let Some(files) = files {
            search_positions(&mut ready, files);
        }
        *previous = Some(items.len());
        show_list(cx, list, Deferred::new(ready), dir, show, Jump::default()).unwrap();
        let items = &cx.editor().buffers.get(list).unwrap().items;
        items.first(|_, item| item.kind == ItemKind::Match).unwrap()
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test thread checks its private fixture directory"
    )]
    fn neither_a_definition_nor_a_listed_reference_creates_a_missing_file() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let inv = h.update(invocation);
        let path = h.path("gone/lib.rs");
        let row = item(path.to_str().unwrap(), 1, "fn gone() {}");
        let target = row.target.clone();
        let direct = h.run("definition", move |core| async move {
            jump(&core, &inv, &target).await
        });
        assert!(matches!(direct, Some(Err(CmdError::User(_)))));
        let dir = h.path("");
        let (list, key) = h.update(|cx| {
            let list = references_buffer(cx, &dir).unwrap();
            (list, render_list(cx, list, &dir, &[row], &mut None, None))
        });
        let listed = h.run("reference", move |core| async move {
            visit_target(&core, list, key, Visit::Here).await
        });
        assert!(matches!(listed, Some(Err(CmdError::User(_)))));
        assert!(!h.path("gone").exists());
        assert!(h.update(|cx| cx.editor().buffers.visiting(&path).is_none()));
    }

    #[test]
    fn an_other_window_list_keeps_the_callers_view_during_preview_and_visit() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write("def.rs", "fn go() {}\n").unwrap();
        h.fixture().write("next.rs", "fn go() {}\n").unwrap();
        h.fixture().write("other.rs", "fn go() {}\n").unwrap();
        let dir = h.path("");
        h.run("references", move |core| async move {
            let jump = Jump {
                other: true,
                hint: None,
            };
            // Visiting here makes the popup the caller of the second lookup.
            for (file, accept) in [("def.rs", Visit::Here), ("next.rs", Visit::Other)] {
                let inv = core.update(invocation).unwrap();
                if accept == Visit::Other {
                    core.read(|r| {
                        let ed = r.editor();
                        let tab = ed.frames.get(inv.frame).unwrap().tab().unwrap();
                        assert_eq!(tab.slot(false).unwrap().view, inv.view);
                        assert_eq!(ed.buffers.visiting(&dir.join("def.rs")), Some(inv.buffer));
                    })
                    .unwrap();
                }
                let rows = Deferred::new(vec![
                    item(dir.join(file).to_str().unwrap(), 1, "fn go() {}"),
                    item(dir.join("other.rs").to_str().unwrap(), 1, "fn go() {}"),
                ]);
                list_locations(&core, &inv, rows, None, dir.clone(), jump)
                    .await
                    .unwrap();
                let (list, key) = core
                    .update(|cx| {
                        assert_eq!(cx.editor().views[inv.view].buffer, inv.buffer);
                        let list = invocation(cx).buffer;
                        let items = &cx.editor().buffers.get(list).unwrap().items;
                        (list, items.first(|_, item| item.kind == ItemKind::Match).unwrap())
                    })
                    .unwrap();
                for how in [Visit::Preview, accept] {
                    visit_target(&core, list, key, how).await.unwrap();
                    core.read(|r| assert_eq!(r.editor().views[inv.view].buffer, inv.buffer))
                        .unwrap();
                }
            }
        })
        .unwrap();
    }

    #[test]
    fn incoming_snippets_keep_pending_visits_and_edited_positions() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write("fast.rs", "// file\nrun();\n").unwrap();
        let path = h.path("fast.rs");
        let dir = h.path("");
        h.run("references", move |core| async move {
            let (list, source) = core
                .update(|cx| (references_buffer(cx, &dir).unwrap(), visit::visit(cx, &path).0))
                .unwrap();
            let mut previous = None;
            let mut render = |summary: &str| {
                let items = [
                    item(path.to_str().unwrap(), 2, "run();"),
                    item("slow.rs", 1, summary),
                ];
                core.update(|cx| render_list(cx, list, &dir, &items, &mut previous, None))
                    .unwrap()
            };
            let mut pending = std::pin::pin!(visit_target(&core, list, render(""), Visit::Here));
            assert!(futures_util::poll!(pending.as_mut()).is_pending());
            render("slow");
            visit::load(&core, source, &CancelToken::never()).await.unwrap();
            pending.await.unwrap();
            core.update(|cx| cx.edit(source).unwrap().insert(0, "\n\n").unwrap())
                .unwrap();
            visit_target(&core, list, render("slow();"), Visit::Here)
                .await
                .unwrap();
            core.update(|cx| {
                let ed = cx.editor();
                ed.flush(source);
                let view = ned_core::list::target::selected_window(ed).unwrap();
                assert_eq!(ed.views[view].sels.primary().head, "\n\n// file\n".len());
            })
            .unwrap();
        })
        .unwrap();
    }

    #[test]
    fn a_late_visit_cannot_replace_a_newer_choice_after_a_snippet() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write("slow.rs", "slow();\n").unwrap();
        h.fixture().write("fast.rs", "fast();\n").unwrap();
        let (dir, slow, fast) = (h.path(""), h.path("slow.rs"), h.path("fast.rs"));
        h.run("references", move |core| async move {
            let (list, source) = core
                .update(|cx| (references_buffer(cx, &dir).unwrap(), visit::visit(cx, &slow).0))
                .unwrap();
            let mut previous = None;
            let mut items = [
                item(slow.to_str().unwrap(), 1, ""),
                item(fast.to_str().unwrap(), 1, "fast();"),
            ];
            let (first, last) = core
                .update(|cx| {
                    let first = render_list(cx, list, &dir, &items, &mut previous, None);
                    let rows = &cx.editor().buffers.get(list).unwrap().items;
                    (first, rows.last(|_, row| row.kind == ItemKind::Match).unwrap())
                })
                .unwrap();
            let mut pending = std::pin::pin!(visit_target(&core, list, first, Visit::Here));
            assert!(futures_util::poll!(pending.as_mut()).is_pending());
            visit_target(&core, list, last, Visit::Here).await.unwrap();
            items[0].summary = Arc::from("slow();");
            core.update(|cx| render_list(cx, list, &dir, &items, &mut previous, None))
                .unwrap();
            visit::load(&core, source, &CancelToken::never()).await.unwrap();
            assert!(matches!(pending.await, Err(CmdError::Cancelled)));
            core.read(|r| {
                let ed = r.editor();
                let view = ned_core::list::target::selected_window(ed).unwrap();
                assert_eq!(ed.views[view].buffer, ed.buffers.visiting(&fast).unwrap());
            })
            .unwrap();
        })
        .unwrap();
    }

    #[test]
    fn a_use_appended_beside_a_definition_follows_the_same_edits() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture()
            .write("both.rs", "// head\nfn run() {}\nrun();\n")
            .unwrap();
        let (dir, path) = (h.path(""), h.path("both.rs"));
        h.run("references", move |core| async move {
            let source = visit::find_noselect(&core, &path, &CancelToken::never())
                .await
                .unwrap();
            let items = [
                item(path.to_str().unwrap(), 2, "fn run() {}"),
                item(path.to_str().unwrap(), 3, "run();"),
            ];
            let mut previous = None;
            let (list, files, key) = core
                .update(|cx| {
                    let files = UseFiles::snapshot(cx.editor(), vec![dir.clone()]);
                    let list = references_buffer(cx, &dir).unwrap();
                    let key = render_list(cx, list, &dir, &items[..1], &mut previous, Some(&files));
                    cx.edit(source).unwrap().insert(0, "\n").unwrap();
                    commit_buffer(cx, source);
                    (list, files, key)
                })
                .unwrap();
            visit_target(&core, list, key, Visit::Here).await.unwrap();
            let (first, last) = core
                .update(|cx| {
                    cx.edit(source).unwrap().insert(0, "\n").unwrap();
                    commit_buffer(cx, source);
                    let first = render_list(cx, list, &dir, &items, &mut previous, Some(&files));
                    let rows = &cx.editor().buffers.get(list).unwrap().items;
                    (first, rows.last(|_, row| row.kind == ItemKind::Match).unwrap())
                })
                .unwrap();
            for (row, prefix) in [(first, "\n\n// head\n"), (last, "\n\n// head\nfn run() {}\n")] {
                visit_target(&core, list, row, Visit::Here).await.unwrap();
                core.read(|r| {
                    let ed = r.editor();
                    let view = ned_core::list::target::selected_window(ed).unwrap();
                    assert_eq!(ed.views[view].sels.primary().head, prefix.len());
                })
                .unwrap();
            }
        })
        .unwrap();
    }

    #[test]
    fn indexed_definitions_share_short_excerpts_but_keep_their_columns() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let line = format!("  {}{}", "界".repeat(600), " fn run() {}".repeat(10));
        h.fixture().write("defs.rs", &line).unwrap();
        let path = Arc::<Path>::from(h.path("defs.rs"));
        let symbols = line
            .match_indices("run")
            .map(|(pos, _)| Symbol {
                name: Arc::from("run"),
                kind: Arc::from("function"),
                container: Arc::from([]),
                at: SymbolAt::File {
                    path: Arc::clone(&path),
                    pos,
                },
                source: symbol_index::SymbolSource::Indexed,
            })
            .collect();
        let rows = h
            .run("definitions", move |core| async move {
                let whole = WholeSymbol::new("run", "_").unwrap();
                symbol_items(&core, symbols, None, &whole, &CancelToken::never())
                    .await
                    .unwrap()
            })
            .unwrap();
        assert_eq!(rows.len(), 10);
        assert!(Arc::ptr_eq(&rows[0].summary, &rows[9].summary));
        assert!(rows[0].summary.len() <= SUMMARY_BYTES);
        for (row, (pos, _)) in rows.iter().zip(line.match_indices("run")) {
            assert!(
                matches!(row.target, Target::Location { at: LocPos::LineCol { col, .. }, .. } if col as usize == pos)
            );
            assert_eq!(row.matched.len(), 10);
        }
    }

    #[test]
    fn a_long_definition_name_stays_searchable_across_an_excerpt_edge() {
        let name = "ø".repeat(65);
        let line = format!("{} {name} {name}", "x".repeat(382));
        let text = Text::from(line.as_str());
        let whole = WholeSymbol::new(&name, "_").unwrap();
        let file = FileRef::Path(PathBuf::from("defs.rs"));
        for positions in [vec![383], vec![383, 514]] {
            let mut rows = Vec::new();
            symbol_lines(&mut rows, &file, &text, positions, &whole, &CancelToken::never()).unwrap();
            if rows.len() == 1 {
                assert_eq!(rows[0].summary.as_ref(), line);
                assert_eq!(rows[0].matched.len(), 2);
            }
            for row in rows {
                let hit = &row.matched[0];
                assert_eq!(&row.summary[hit.start as usize..hit.end as usize], name);
            }
        }
    }

    #[test]
    fn distant_matches_share_a_bounded_excerpt_on_character_boundaries() {
        let line = format!("  {}needle  ", "界".repeat(20_000));
        let mut items = [item("file", 1, ""), item("file", 1, "")];
        let hits = [0, 1].map(|index| LineMatch {
            index,
            line: 0,
            start: 20_002,
            end: Some(u32::MAX),
        });
        summarize(&line, &hits, &mut items, PositionEncoding::Utf16);
        assert!(Arc::ptr_eq(&items[0].summary, &items[1].summary));
        assert!(items[0].summary.len() <= SUMMARY_BYTES);
        let range = &items[0].matched[0];
        assert_eq!(
            &items[0].summary[range.start as usize..range.end as usize],
            "needle"
        );
    }
}
