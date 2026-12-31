// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Feed document and project definitions to the shared symbol index.
//! Serialize passes per project so an older read cannot overwrite a newer one.
//! A file stays indexed until the last project holding it lets go.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::future::{LocalBoxFuture, try_join_all};
use futures_util::{StreamExt, TryStreamExt};
use ned_base::{
    BatchLimits, BufferId, CancelToken, Deferred, ErrorKind, FrameId, Kinded, LanguageId, Prio, TimerId,
    Version, defer_drop,
};
use ned_complete::pickers::external::{fd_command_line, fd_lists_with_nul};
use ned_complete::pickers::files::project_files;
use ned_complete::pickers::symbols::{self as symbol_picker, ItemFaces};
use ned_complete::session::{self, Choice, SearchReport, SessionSpec, SortOrder};
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};
use ned_complete::symbol_index::{
    self, IndexedMember, Stamp, Symbol, SymbolAt, SymbolFeeder, SymbolIndex, SymbolSource,
};
use ned_core::command::args::{ArgSpec, ArgValue, Args, Initial};
use ned_core::diagnostics::store::Severity;
use ned_core::files::encoding;
use ned_core::files::save::OnFileSaved;
use ned_core::list::{FileRef, Target};
use ned_core::project::ProjectRoot;
use ned_core::project::root::{dir_name, expanded, find_root, normalize};
use ned_core::prompt::{self, Asker, SHELL_MAP};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::shell;
use ned_core::syntax::languages::{self, LanguageService, Prepared as LanguagePrepared};
use ned_core::syntax::state::{self, Tag};
use ned_core::value::Value;
use ned_core::{
    AsyncCx, Callback, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, TaskScope,
};
use ned_lang::registry::SNIFF_BYTES;
use ned_lang::{Languages, ParseJob, QueryKind, QuerySet, run_parse};
use ned_lsp::lsp_types::{
    self, DocumentSymbol, DocumentSymbolResponse, OneOf, SymbolKind, WorkspaceSymbolResponse, request as req,
};
use ned_lsp::{PositionEncoding, ServerHandle, Uri};
use ned_platform::dirs::Dirs;
use ned_platform::fs::ssh::RemoteName;
use ned_platform::fs::{self, Bytes, Expect, FileKind, SaveRequest, ops};
use ned_platform::remote::names::{host_path_of_bytes, join_reported, remote_name};
use ned_platform::watch::{
    ChangeKind, Depth, FsBatch, FsSink, IgnoreFiles, MAX_CHANGES, WatchHub, WatchSpec, WatchSub,
};
use ned_proc::spec::Capture;
use ned_proc::{ChildContext, Collector, JobError, JobIo, JobSpec, KillPolicy, Owner, Session};
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use tokio::sync::{Mutex, Notify, OwnedMutexGuard};

use crate::attach::{self, Prepared, lsp_error};
use crate::definitions;
use crate::index_cache::{self, Cache, CachedFile, FileSet};
use crate::moved::{self, Moves};
use crate::util::{check_exit, provider_enabled};

fn kind_name(kind: SymbolKind) -> String {
    format!("{kind:?}")
}

fn nested(prepared: &Prepared, symbols: &[DocumentSymbol], path: &mut Vec<Arc<str>>, out: &mut Vec<Symbol>) {
    for symbol in symbols {
        let name: Arc<str> = Arc::from(symbol.name.as_str());
        out.push(Symbol {
            name: Arc::clone(&name),
            kind: Arc::from(kind_name(symbol.kind)),
            container: Arc::from(path.as_slice()),
            at: SymbolAt::Buffer {
                buffer: prepared.buffer,
                pos: prepared.bytes(symbol.selection_range).start,
            },
            source: SymbolSource::Lsp,
        });
        if let Some(children) = &symbol.children {
            path.push(name);
            nested(prepared, children, path, out);
            path.pop();
        }
    }
}

/// Convert positions on the CPU pool because each lookup costs O(log n).
fn document_symbols(prepared: &Prepared, answer: DocumentSymbolResponse) -> Vec<Symbol> {
    let mut out = Vec::new();
    match answer {
        DocumentSymbolResponse::Nested(symbols) => nested(prepared, &symbols, &mut Vec::new(), &mut out),
        DocumentSymbolResponse::Flat(symbols) => {
            for symbol in symbols {
                let container: Arc<[Arc<str>]> = match &symbol.container_name {
                    Some(container) if !container.is_empty() => Arc::from([Arc::from(container.as_str())]),
                    _ => Arc::from(Vec::new()),
                };
                out.push(Symbol {
                    name: Arc::from(symbol.name.as_str()),
                    kind: Arc::from(kind_name(symbol.kind)),
                    container,
                    at: SymbolAt::Buffer {
                        buffer: prepared.buffer,
                        pos: prepared.bytes(symbol.location.range).start,
                    },
                    source: SymbolSource::Lsp,
                });
            }
        }
    }
    out
}

struct LspSymbols;

impl SymbolFeeder for LspSymbols {
    fn name(&self) -> &str {
        "lsp"
    }

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool {
        attach::server_for(ed, buffer)
            .and_then(|server| server.capabilities())
            .is_some_and(|caps| provider_enabled(caps.document_symbol_provider.as_ref()))
    }

    fn symbols(
        &self,
        core: &AsyncCx,
        buffer: BufferId,
        cancel: CancelToken,
    ) -> LocalBoxFuture<'static, Result<(Version, Vec<Symbol>), CmdError>> {
        let core = core.clone();
        Box::pin(async move {
            let server = core
                .read(|r| attach::server_for(r.editor(), buffer))?
                .ok_or_else(attach::no_server)?;
            let _permit = server
                .try_outline()
                .ok_or_else(|| CmdError::user("Server busy"))?;
            let prepared = attach::prepare(&core, buffer, &cancel).await?;
            if prepared.server.id() != server.id() {
                return Err(attach::no_server());
            }
            let params = lsp_types::DocumentSymbolParams {
                text_document: prepared.document(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            };
            let answer = prepared
                .server
                .request::<req::DocumentSymbolRequest>(params, &cancel)
                .await
                .map_err(|err| lsp_error(&err))?;
            let Some(answer) = answer else {
                return Ok((prepared.synced.version, Vec::new()));
            };
            let version = prepared.synced.version;
            let pool = core.services().cpu.clone();
            let symbols = pool
                .run(Prio::Interactive, cancel, move |_| {
                    document_symbols(&prepared, answer)
                })
                .await?;
            Ok((version, symbols))
        })
    }
}

/// Files above this size are read and parsed individually, outside the parallel batches.
const BATCH_FILE_BYTES: u64 = 2 << 20;

/// Enough input for the language detector even with a UTF-16 mark and two bytes per ASCII character.
const INDEX_HEAD_LIMIT: u64 = (2 * SNIFF_BYTES + 2) as u64;

const INDEX_BATCH: usize = 32;

/// Bound metadata checks and counting per poll, even on a full rescan.
const CACHE_BATCH: usize = 256;

const WATCH_DEBOUNCE: Duration = Duration::from_millis(300);
/// The maximum wait from the first event in a batch.
const WATCH_LATENCY: Duration = Duration::from_secs(2);

const SAVE_DEBOUNCE: Duration = Duration::from_secs(10);

/// Bounds the carry for a command that never terminates a filename.
const MAX_PATH_LINE: usize = 1 << 20;

const HISTORY: &str = "index-files";

/// Redefining a language keeps its id but retires its prepared queries.
#[derive(Clone)]
struct FileStamp {
    source: Stamp,
    language: LanguageId,
    detection: u64,
    queries: Weak<QuerySet>,
    tags: u64,
}

impl FileStamp {
    fn current(&self, detection: u64, service: Option<&LanguageService>) -> bool {
        self.detection == detection
            && service
                .and_then(|s| s.prepared(self.language))
                .is_some_and(|ready| std::ptr::eq(self.queries.as_ptr(), Arc::as_ptr(&ready.queries)))
    }
}

type FileStamps = BTreeMap<PathBuf, FileStamp>;
// Only the project's worker mutates stamps. Short lookups use recursive reads so a
// queued writer behind a cache reader cannot block the editor for the whole save.
#[derive(Default)]
struct ProjectStamps {
    owner: symbol_index::FileOwner,
    files: RwLock<FileStamps>,
    // A cache must pair each stamp with the definitions from the same pass.
    publication: Arc<Mutex<()>>,
}

impl Drop for ProjectStamps {
    fn drop(&mut self) {
        let files = self.files.get_mut();
        if !files.is_empty() {
            defer_drop(std::mem::take(files));
        }
    }
}

type Stamps = Arc<ProjectStamps>;

/// Serialize conflict checks and swaps. Wait for a project's cache first so it
/// cannot hold up other projects. Neither wait needs a CPU worker.
#[derive(Default)]
struct Publishing(Arc<Mutex<()>>);

async fn publication(
    core: &AsyncCx,
    stamps: &Stamps,
    cancel: &CancelToken,
) -> Result<(OwnedMutexGuard<()>, OwnedMutexGuard<()>), CmdError> {
    let shared = core.update(|cx| Arc::clone(&cx.editor().ext.get_or_default::<Publishing>().0))?;
    ned_core::command::args::cancellable(cancel, async {
        let project = Arc::clone(&stamps.publication).lock_owned().await;
        (project, shared.lock_owned().await)
    })
    .await
}

/// Path ordering compares components, so a directory's subtree is one contiguous range.
fn subtree<'a, T>(files: &'a BTreeMap<PathBuf, T>, dir: &'a Path) -> impl Iterator<Item = &'a PathBuf> {
    use std::ops::Bound::{Included, Unbounded};
    files
        .range::<Path, _>((Included(dir), Unbounded))
        .map(|(path, _)| path)
        .take_while(move |path| path.starts_with(dir))
}

/// The index keeps every definition, so share kind strings and empty containers within a file.
fn file_definitions(path: &Arc<Path>, tags: Vec<Tag>) -> Vec<Symbol> {
    let none: Arc<[Arc<str>]> = Arc::from(Vec::new());
    let mut kinds: SmallVec<[Arc<str>; 8]> = SmallVec::new();
    tags.into_iter()
        .map(|tag| {
            let kind = match kinds.iter().find(|k| **k == tag.kind) {
                Some(kind) => Arc::clone(kind),
                None => {
                    kinds.push(Arc::clone(&tag.kind));
                    tag.kind
                }
            };
            let container = if tag.path.is_empty() {
                Arc::clone(&none)
            } else {
                tag.path
            };
            Symbol {
                name: tag.name,
                kind,
                container,
                at: SymbolAt::File {
                    path: Arc::clone(path),
                    pos: tag.name_range.start,
                },
                source: SymbolSource::Indexed,
            }
        })
        .collect()
}

/// Strip the byte-order mark as on a file visit so positions match the buffer.
fn file_symbols(
    path: &Arc<Path>,
    bytes: &[u8],
    language: LanguageId,
    ratio: f64,
    prepared: &LanguagePrepared,
    cancel: &CancelToken,
) -> Option<Vec<Symbol>> {
    let (text, _) = encoding::decode(bytes).ok()?;
    let bytes_per_line = text.len() / text.line_count().max(1) as usize;
    let mut job = ParseJob::new(language, prepared.grammar.clone(), text, Version::ZERO);
    job.max_bytes = state::auto_tree_max(ratio, bytes_per_line);
    let parsed = run_parse(job, cancel).ok()?.parsed;
    Some(file_definitions(
        path,
        state::compute_tags(&parsed, &prepared.queries, None),
    ))
}

#[derive(Debug, Default)]
struct Indexed {
    files: usize,
    skipped: usize,
    changed: bool,
    /// Existing files outside the project's set. For a command's set, a new file here in a
    /// language with a tags query triggers another run of the command.
    outside: FxHashSet<PathBuf>,
    directories: Vec<PathBuf>,
}

/// A competing language can change detection without changing this tags query.
fn index_fingerprint(detection: u64, tags: u64) -> u64 {
    xxhash_rust::xxh3::xxh3_64_with_seed(&detection.to_le_bytes(), tags)
}

struct Tagged {
    ready: LanguagePrepared,
    tags: u64,
}

async fn tagged(core: &AsyncCx, id: LanguageId, cancel: &CancelToken) -> Result<Option<Tagged>, CmdError> {
    let ready = match languages::prepare_at(core, id, Prio::Background).await {
        Ok(Some(ready)) => ready,
        Err(CmdError::Cancelled) => return Err(CmdError::Cancelled),
        // One broken language must not stop indexing the others.
        Ok(None) | Err(_) => return Ok(None),
    };
    let queries = Arc::clone(&ready.queries);
    let tags = core
        .services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |_| {
            queries.complete();
            queries.fingerprint(QueryKind::Tags)
        })
        .await?;
    Ok(tags.map(|tags| Tagged { ready, tags }))
}

/// Cached files need no parsing, so avoid compiling the full set of queries.
async fn fingerprint(
    core: &AsyncCx,
    id: LanguageId,
    cancel: &CancelToken,
) -> Result<Option<(u64, Weak<QuerySet>)>, CmdError> {
    let Some(ready) = languages::prepare_at(core, id, Prio::Background)
        .await
        .ok()
        .flatten()
    else {
        return Ok(None);
    };
    let queries = Arc::clone(&ready.queries);
    let fingerprint = core
        .services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |_| {
            queries.fingerprint(QueryKind::Tags)
        })
        .await?;
    Ok(fingerprint.map(|value| (value, Arc::downgrade(&ready.queries))))
}

/// Keep the bytes when the head was the whole file, so parsing needs no second read.
#[derive(Clone)]
struct SourceFile {
    path: PathBuf,
    language: LanguageId,
    tree_bytes_per_byte: f64,
    bytes: Option<Bytes>,
}

#[derive(Clone, Copy)]
struct FileInput {
    stamp: Stamp,
    len: u64,
}

struct TaggedFiles {
    files: Vec<SourceFile>,
    prepared: FxHashMap<LanguageId, Tagged>,
    /// For invalid headers, whether the filename alone identifies a language.
    undecodable: FxHashMap<PathBuf, bool>,
}

/// A file can disappear between listing and reading. Other I/O errors stop the pass before it publishes.
fn file_input<T>(path: &Path, result: io::Result<T>) -> Result<Option<T>, CmdError> {
    match ned_platform::fs::if_present(result) {
        // A file in place of a parent directory also rules out this path.
        Err(err) if err.kind() == io::ErrorKind::NotADirectory => Ok(None),
        Err(err) => Err(CmdError::user(format!("{}: {err}", path.display()))),
        Ok(value) => Ok(value),
    }
}

/// The flag is true if the file continues past these bytes.
type FileHead = (Bytes, bool);

async fn tagged_languages(
    core: &AsyncCx,
    languages: &Arc<Languages>,
    paths: Vec<(PathBuf, Option<FileHead>)>,
    cancel: &CancelToken,
) -> Result<TaggedFiles, CmdError> {
    let vfs = &core.services().vfs;
    let reads = paths.into_iter().map(|(path, head)| async move {
        let read = match head {
            Some(head) => Some(head),
            None => file_input(&path, vfs.read_head(&path, INDEX_HEAD_LIMIT).await)?,
        };
        Ok::<_, CmdError>((path, read))
    });
    let reads = futures_util::stream::iter(reads)
        .buffered(INDEX_BATCH)
        .try_collect::<Vec<_>>();
    let heads = ned_core::command::args::cancellable(cancel, reads).await??;
    let registry = Arc::clone(languages);
    let (mut files, undecodable) = core
        .services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |_| {
            let mut undecodable = FxHashMap::default();
            let files: Vec<SourceFile> = heads
                .into_iter()
                .filter_map(|(path, read)| {
                    let (bytes, more) = read?;
                    let Some(head) = encoding::decode_head(&bytes, more) else {
                        let recognized = registry.for_file(&path, "").is_some();
                        undecodable.insert(path, recognized);
                        return None;
                    };
                    let language = registry.for_file_head(&path, &head)?;
                    Some(SourceFile {
                        path,
                        language,
                        tree_bytes_per_byte: registry.get(language)?.fontify.tree_bytes_per_byte,
                        bytes: (!more).then_some(bytes),
                    })
                })
                .collect();
            (files, undecodable)
        })
        .await?;
    let mut prepared: FxHashMap<LanguageId, Option<Tagged>> = FxHashMap::default();
    for id in files.iter().map(|file| file.language) {
        if prepared.contains_key(&id) {
            continue;
        }
        let ready = tagged(core, id, cancel).await?;
        prepared.insert(id, ready);
    }
    files.retain(|file| prepared.get(&file.language).is_some_and(Option::is_some));
    let prepared = prepared
        .into_iter()
        .filter_map(|(id, p)| Some((id, p?)))
        .collect();
    Ok(TaggedFiles {
        files,
        prepared,
        undecodable,
    })
}

/// A host with coarse times can verify a whole batch in one trip. If it
/// cannot supply the sums, the usual bounded reads still check the bytes.
async fn check_host_files(
    core: &AsyncCx,
    read: &mut FxHashMap<PathBuf, FileInput>,
    checks: &mut FxHashMap<PathBuf, Stamp>,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    let Some(hosts) = core.read(|r| ned_core::files::remote::hosts(r.editor()).cloned())? else {
        return Ok(());
    };
    let mut groups = FxHashMap::<_, Vec<_>>::default();
    for path in checks.keys() {
        if ned_platform::fs::ssh::is_remote(path)
            && let Ok(name) = RemoteName::operand(path)
        {
            groups.entry(name.key()).or_default().push((path.clone(), name));
        }
    }
    for group in groups.into_values() {
        let (paths, names): (Vec<_>, Vec<_>) = group.into_iter().unzip();
        let sums = ned_core::command::args::cancellable(cancel, hosts.sha256_many(names)).await?;
        if let Ok(sums) = sums {
            for (path, sum) in paths.into_iter().zip(sums) {
                if checks.remove(&path) == Some(read[&path].stamp.with_bytes(sum.as_bytes())) {
                    read.remove(&path);
                }
            }
        }
    }
    Ok(())
}

async fn check_contents(
    core: &AsyncCx,
    read: &mut FxHashMap<PathBuf, FileInput>,
    mut checks: FxHashMap<PathBuf, Stamp>,
    changes: &mut FileChanges,
    cancel: &CancelToken,
) -> Result<FxHashMap<PathBuf, FileHead>, CmdError> {
    enum Checked {
        Missing,
        Unchanged,
        Changed(FileHead),
    }
    check_host_files(core, read, &mut checks, cancel).await?;
    let vfs = &core.services().vfs;
    let mut changed = FxHashMap::default();
    let checks: Vec<_> = checks.into_iter().collect();
    for batch in checks.chunks(INDEX_BATCH) {
        let reads = batch.iter().map(|(path, old)| {
            let stamp = read[path].stamp;
            async move {
                let bytes = file_input(path, vfs.read_head(path, BATCH_FILE_BYTES).await)?;
                Ok::<_, CmdError>((path.clone(), *old, stamp, bytes))
            }
        });
        let files = ned_core::command::args::cancellable(cancel, try_join_all(reads)).await??;
        let checked = core
            .services()
            .cpu
            .run(Prio::Background, cancel.clone(), move |_| {
                files
                    .into_iter()
                    .map(|(path, old, stamp, bytes)| {
                        let result = match bytes {
                            None => Checked::Missing,
                            Some((b, false)) if stamp.observed(&path, &b) == old => Checked::Unchanged,
                            Some((b, _)) if b.len() > INDEX_HEAD_LIMIT as usize => {
                                let head = Bytes::copy_from_slice(&b[..INDEX_HEAD_LIMIT as usize]);
                                Checked::Changed((head, true))
                            }
                            Some(head) => Checked::Changed(head),
                        };
                        (path, result)
                    })
                    .collect::<Vec<_>>()
            })
            .await?;
        for (path, result) in checked {
            match result {
                Checked::Unchanged => {
                    read.remove(&path);
                }
                Checked::Changed(head) => {
                    changed.insert(path, head);
                }
                Checked::Missing => {
                    read.remove(&path);
                    changes.remove(path);
                }
            }
        }
    }
    Ok(changed)
}

/// A file may have grown since the metadata check.
fn bounded_input(path: &Path, result: io::Result<Bytes>) -> Result<Option<Bytes>, CmdError> {
    match result {
        Err(err) if err.kind() == io::ErrorKind::FileTooLarge => Ok(None),
        result => file_input(path, result),
    }
}

type Parsed = Vec<(PathBuf, Stamp, LanguageId, Option<Vec<Symbol>>)>;

async fn parse_batch(
    core: &AsyncCx,
    batch: Vec<SourceFile>,
    inputs: &FxHashMap<PathBuf, FileInput>,
    prepared: Arc<FxHashMap<LanguageId, Tagged>>,
    cancel: &CancelToken,
) -> Result<Parsed, CmdError> {
    let vfs = &core.services().vfs;
    let together = batch.len() > 1;
    let reads = batch.into_iter().map(|file| async move {
        let ratio = file.tree_bytes_per_byte;
        let limit = state::auto_tree_max(ratio, 0) as u64;
        let limit = if together {
            limit.min(BATCH_FILE_BYTES)
        } else {
            limit
        };
        let input = inputs[&file.path];
        let bytes = match file.bytes {
            _ if input.len > limit => None,
            Some(bytes) => Some(bytes),
            None => bounded_input(&file.path, vfs.read_max(&file.path, limit).await)?,
        };
        Ok::<_, CmdError>((file.path, file.language, ratio, input.stamp, bytes))
    });
    let reads = ned_core::command::args::cancellable(cancel, try_join_all(reads)).await??;
    Ok(core
        .services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |tok| {
            reads
                .into_iter()
                .map(|(path, language, ratio, mut stamp, bytes)| {
                    let symbols = bytes.and_then(|bytes| {
                        stamp = stamp.observed(&path, &bytes);
                        let shared = Arc::from(path.as_path());
                        file_symbols(&shared, &bytes, language, ratio, &prepared[&language].ready, tok)
                    });
                    (path, stamp, language, symbols)
                })
                .collect()
        })
        .await?)
}

/// Changes accumulated by a pass. Only a complete pass updates the shared index.
#[derive(Default)]
struct FileChanges {
    updates: Option<symbol_index::FileUpdates>,
    files: BTreeMap<PathBuf, (FileStamp, Arc<[Symbol]>)>,
    removed: BTreeSet<PathBuf>,
}

// A listing may fail or be dropped after producing the entire project.
impl Drop for FileChanges {
    fn drop(&mut self) {
        if !self.files.is_empty() || !self.removed.is_empty() {
            defer_drop((std::mem::take(&mut self.files), std::mem::take(&mut self.removed)));
        }
    }
}

impl FileChanges {
    fn remove(&mut self, path: PathBuf) {
        if let Some(old) = self.files.remove(&path) {
            defer_drop(old);
        }
        self.removed.insert(path);
    }

    fn update_stamps(&self, stamps: &ProjectStamps) {
        for path in &self.removed {
            stamps.files.write().remove(path);
        }
        for (path, (stamp, _)) in &self.files {
            stamps.files.write().insert(path.clone(), stamp.clone());
        }
    }

    /// Check the whole pass before changing any stamps or definitions. The next
    /// check must cover writes during the re-read as well.
    fn try_publish(
        &mut self,
        index: &SymbolIndex,
        project: &ProjectStamps,
        cancel: &CancelToken,
    ) -> Result<Option<Deferred<Vec<PathBuf>>>, CmdError> {
        if let Some(updates) = &self.updates {
            let mut conflicts = Vec::new();
            for path in updates.take() {
                cancel.check()?;
                if self.files.contains_key(path.as_ref()) {
                    conflicts.push(path.to_path_buf());
                }
            }
            if !conflicts.is_empty() {
                return Ok(Some(Deferred::new(conflicts)));
            }
        }
        self.updates = None;
        cancel.check()?;
        self.update_stamps(project);
        let leaving = std::mem::take(&mut self.removed);
        let files = std::mem::take(&mut self.files)
            .into_iter()
            .map(|(path, (stamp, symbols))| (Arc::from(path), Some(stamp.source), stamp.language, symbols));
        index.replace_files(Some(&project.owner), leaving.iter().map(PathBuf::as_path), files);
        Ok(None)
    }

    /// Re-read only files another project published during this pass, with both locks released.
    async fn publish(
        mut self,
        core: &AsyncCx,
        stamps: &Stamps,
        cancel: &CancelToken,
    ) -> Result<(), CmdError> {
        if self.files.is_empty() && self.removed.is_empty() {
            return Ok(());
        }
        let index = core.read(|r| SymbolIndex::of(r.editor()))?;
        loop {
            cancel.check()?;
            let locks = publication(core, stamps, cancel).await?;
            let (index, project, token) = (index.clone(), Arc::clone(stamps), cancel.clone());
            let retry = core
                .services()
                .cpu
                .run(Prio::Background, CancelToken::detached(), move |_| {
                    let _locks = locks;
                    let conflicts = self.try_publish(&index, &project, &token)?;
                    Ok::<_, CmdError>(conflicts.map(|paths| (self, paths)))
                })
                .await??;
            let Some((pending, conflicts)) = retry else {
                return Ok(());
            };
            self = pending;
            for paths in conflicts.chunks(CACHE_BATCH) {
                prepare_files(core, paths.to_vec(), stamps, true, None, &mut self, cancel).await?;
            }
        }
    }

    fn remove_subtrees(&mut self, stamps: &FileStamps, dirs: Vec<PathBuf>) {
        for dir in dirs {
            self.removed.extend(subtree(stamps, &dir).cloned());
            let pending: Vec<_> = subtree(&self.files, &dir).cloned().collect();
            for path in pending {
                self.remove(path);
            }
        }
    }
}

async fn prepare_files(
    core: &AsyncCx,
    paths: Vec<PathBuf>,
    stamps: &Stamps,
    force: bool,
    members: Option<&FxHashSet<PathBuf>>,
    changes: &mut FileChanges,
    cancel: &CancelToken,
) -> Result<Indexed, CmdError> {
    if changes.updates.is_none() {
        changes.updates = Some(core.read(|r| SymbolIndex::of(r.editor()).watch_files())?);
    }
    let stats =
        ned_core::command::args::cancellable(cancel, core.services().vfs.stat_many_checked(paths.clone()))
            .await?
            .map_err(|err| CmdError::user(err.to_string()))?;
    if stats.len() != paths.len() {
        return Err(CmdError::user("Incomplete file metadata for the index"));
    }
    let mut done = Indexed::default();
    let mut dirs = Vec::new();
    let mut read = FxHashMap::default();
    let mut checks = FxHashMap::default();
    let registry = core.read(|r| {
        let service = r.editor().ext.get::<LanguageService>();
        let registry = languages::languages(r.editor());
        let detection = registry.detection_fingerprint();
        let published = stamps.files.read_recursive();
        for (path, result) in paths.into_iter().zip(stats) {
            let known = changes
                .files
                .get(&path)
                .map(|entry| &entry.0)
                .or_else(|| published.get(&path));
            match file_input(&path, result)? {
                Some(stat) if stat.kind == FileKind::File => {
                    if known.is_none() && members.is_some_and(|m| !m.contains(&path)) {
                        done.outside.insert(path);
                        continue;
                    }
                    let stamp = Stamp::of(&stat);
                    let previous = known.filter(|s| !force && s.current(detection, service));
                    if !stamp.current(previous.map(|s| s.source)) {
                        if stat.len <= BATCH_FILE_BYTES
                            && stamp.needs_bytes()
                            && let Some(previous) = previous
                        {
                            checks.insert(path.clone(), previous.source);
                        }
                        read.insert(path, FileInput { stamp, len: stat.len });
                    }
                }
                _ if known.is_some() => changes.remove(path),
                None if subtree(&published, &path).next().is_some()
                    || subtree(&changes.files, &path).next().is_some() =>
                {
                    dirs.push(path);
                }
                Some(stat) if force && stat.kind == FileKind::Dir => done.directories.push(path),
                _ => {}
            }
        }
        Ok::<_, CmdError>(Arc::clone(registry))
    })??;
    if !dirs.is_empty() {
        let snapshot = Arc::clone(stamps);
        let mut pending = std::mem::take(changes);
        *changes = core
            .services()
            .cpu
            .run(Prio::Background, cancel.clone(), move |_| {
                pending.remove_subtrees(&snapshot.files.read(), dirs);
                pending
            })
            .await?;
    }
    let mut verified = if checks.is_empty() {
        FxHashMap::default()
    } else {
        check_contents(core, &mut read, checks, changes, cancel).await?
    };
    if read.is_empty() {
        done.changed = !changes.removed.is_empty() || !changes.files.is_empty();
        return Ok(done);
    }
    let paths = read.keys().map(|p| (p.clone(), verified.remove(p))).collect();
    let TaggedFiles {
        files,
        prepared,
        undecodable,
    } = tagged_languages(core, &registry, paths, cancel).await?;
    let kept: FxHashSet<_> = files.iter().map(|file| &file.path).collect();
    for path in read.keys().filter(|p| !kept.contains(*p)) {
        let known = changes.files.contains_key(path) || stamps.files.read_recursive().contains_key(path);
        if undecodable.get(path).is_some_and(|by_name| known || *by_name) {
            done.skipped += 1;
        }
        if known {
            changes.remove(path.clone());
        }
    }
    let prepared = Arc::new(prepared);
    let width = core.services().cpu.budget().size().max(1);
    let (single, grouped): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|f| read[&f.path].len > BATCH_FILE_BYTES);
    let batches = futures_util::stream::iter(grouped.chunks(INDEX_BATCH).map(<[_]>::to_vec))
        .map(|batch| parse_batch(core, batch, &read, Arc::clone(&prepared), cancel))
        .buffer_unordered(width);
    let singles = futures_util::stream::iter(single)
        .then(|file| parse_batch(core, vec![file], &read, Arc::clone(&prepared), cancel));
    let mut batches = std::pin::pin!(batches.chain(singles));
    while let Some(parsed) = batches.next().await {
        for (path, stamp, language, symbols) in parsed? {
            cancel.check()?;
            let Some(symbols) = symbols else {
                done.skipped += 1;
                changes.remove(path);
                continue;
            };
            let stamp = FileStamp {
                source: stamp,
                language,
                detection: registry.detection_fingerprint(),
                queries: Arc::downgrade(&prepared[&language].ready.queries),
                tags: prepared[&language].tags,
            };
            if let Some(previous) = changes.files.insert(path, (stamp, Arc::from(symbols))) {
                defer_drop(previous);
            }
            done.files += 1;
        }
    }
    cancel.check()?;
    done.changed = !changes.removed.is_empty() || !changes.files.is_empty();
    Ok(done)
}

/// Resolve the shell and its arguments in the invoking buffer.
#[derive(Clone, Debug)]
struct Given {
    set: FileSet,
    argv: Rc<[OsString]>,
}

impl Given {
    fn new(core: &AsyncCx, buffer: BufferId, set: FileSet) -> Result<Given, CmdError> {
        let argv = match &set {
            FileSet::Command(line) => {
                let env = Arc::clone(&core.services().env);
                let (program, args) = core.read(|r| shell::command_line(r.editor(), &env, buffer, line))?;
                std::iter::once(program).chain(args).collect()
            }
            FileSet::Project | FileSet::Paths(_) => Rc::from([]),
        };
        Ok(Given { set, argv })
    }
}

struct ListingSink {
    stdout: Option<tokio::sync::mpsc::Sender<ned_proc::OutputBatch>>,
    errors: Box<dyn ned_proc::OutputSink>,
}

impl ned_proc::OutputSink for ListingSink {
    #[expect(
        clippy::disallowed_methods,
        reason = "stdout runs on the job's I/O thread or a blocking relay worker; backpressure keeps the filename queue bounded"
    )]
    fn batch(&mut self, batch: ned_proc::OutputBatch) {
        if batch.stream == ned_proc::OutputStream::Stdout {
            if let Some(tx) = &self.stdout {
                let _ = tx.blocking_send(batch);
            }
        } else {
            self.errors.batch(batch);
        }
    }

    fn exited(&mut self, _: &ned_proc::ExitInfo) {
        self.stdout.take();
    }
}

/// A read may end at a line break inside fd's first name, before the first NUL.
fn listing_separator(command: &str) -> u8 {
    if fd_lists_with_nul(command) { 0 } else { b'\n' }
}

/// Decodes only complete filenames. Absolute paths belong to the host that ran the command.
fn listed_paths(
    root: &Path,
    prefix: Option<&str>,
    carry: &mut Vec<u8>,
    bytes: &[u8],
    eof: bool,
    separator: u8,
) -> Result<Vec<PathBuf>, CmdError> {
    carry.extend_from_slice(bytes);
    let end = if eof {
        carry.len()
    } else {
        carry.iter().rposition(|b| *b == separator).map_or(0, |i| i + 1)
    };
    if carry
        .split(|b| *b == separator)
        .any(|line| line.len() > MAX_PATH_LINE)
    {
        return Err(CmdError::user("Filename exceeds the index listing limit"));
    }
    let resolve = |path: &Path| {
        if let Some(prefix) = prefix
            && ned_platform::path::is_posix_absolute(path)
        {
            return normalize(&remote_name(prefix, path));
        }
        normalize(&join_reported(root, path))
    };
    let paths = carry[..end]
        .split_inclusive(|b| *b == separator)
        .map(|line| match line.strip_suffix(&[separator]) {
            Some(name) if separator == b'\n' => name.strip_suffix(b"\r").unwrap_or(name),
            Some(name) => name,
            None => line,
        })
        .filter(|name| !name.is_empty())
        .map(|name| match std::str::from_utf8(name) {
            Ok(text) if prefix.is_none() => resolve(Path::new(text)),
            Ok(_) | Err(_) => resolve(&host_path_of_bytes(name)),
        })
        .collect();
    carry.drain(..end);
    Ok(paths)
}

fn job_dir(root: &Path) -> std::borrow::Cow<'_, Path> {
    ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Index, root)
}

async fn command_files(
    core: &AsyncCx,
    root: &Path,
    line: &str,
    argv: &[OsString],
    stamps: &Stamps,
    changes: &mut FileChanges,
    cancel: &CancelToken,
) -> Result<(Indexed, Deferred<FxHashSet<PathBuf>>), CmdError> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| CmdError::user("No index command"))?;
    let services = core.services().clone();
    let spec = JobSpec {
        program: services.jobs.program(program),
        args: args.to_vec(),
        cwd: job_dir(root).into_owned(),
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Stream,
            stderr: Capture::Stream,
        },
        input: None,
        label: format!("index files: {line}"),
        session: Session::Group,
        owner: Owner::Feature("index"),
        kill: KillPolicy::immediate(),
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    let prefix = RemoteName::parse(&spec.cwd).map(|name| Arc::<str>::from(name.prefix()));
    let collector = Collector::limited(64 << 10);
    let (tx, mut output) = tokio::sync::mpsc::channel(8);
    let activity = ned_core::redisplay::modeline::RunningActivity::begin(
        core,
        "index.files",
        format!("Listing files to index in {}", root.display()),
    )?;
    let handle = services.jobs.spawn(
        spec,
        Box::new(ListingSink {
            stdout: Some(tx),
            errors: collector.sink(),
        }),
    );
    let _guard = handle.terminate_on_drop();
    match handle.started().await {
        Ok(_) => {}
        Err(JobError::Cancelled) => return Err(CmdError::Cancelled),
        Err(err) => return Err(CmdError::user(format!("{line}: {err}"))),
    }
    let mut members = Deferred::new(FxHashSet::default());
    let separator = listing_separator(line);
    let mut carry = Vec::new();
    let directory: Arc<Path> = Arc::from(root);
    let mut done = Indexed::default();
    let progress = |discovered: usize, parsed: usize| {
        activity.progress(format!(
            "Indexing {}: {discovered} found, {parsed} parsed",
            dir_name(root)
        ));
    };
    loop {
        let batch = ned_core::command::args::cancellable(cancel, output.recv()).await?;
        let eof = batch.is_none();
        let dir = Arc::clone(&directory);
        let prefix = prefix.clone();
        // Even one insertion can rehash every path seen so far.
        let paths;
        (members, carry, paths) = services
            .cpu
            .run(Prio::Background, cancel.clone(), move |_| {
                let bytes = batch.as_ref().map_or(&[][..], |b| b.bytes.as_ref());
                let mut paths = listed_paths(&dir, prefix.as_deref(), &mut carry, bytes, eof, separator)?;
                paths.retain(|p| members.insert(p.clone()));
                Ok::<_, CmdError>((members, carry, paths))
            })
            .await??;
        if !paths.is_empty() {
            progress(members.len(), done.files);
        }
        for paths in paths.chunks(CACHE_BATCH) {
            let parsed = prepare_files(core, paths.to_vec(), stamps, false, None, changes, cancel).await?;
            done.files += parsed.files;
            done.skipped += parsed.skipped;
            progress(members.len(), done.files);
        }
        if eof {
            break;
        }
    }
    let exit = handle.exited().await;
    if cancel.is_cancelled() {
        return Err(CmdError::Cancelled);
    }
    let finished = collector.finish(exit);
    check_exit(&finished, line)?;
    Ok((done, members))
}

async fn index_listed(
    core: &AsyncCx,
    root: &Path,
    given: &Given,
    stamps: &Stamps,
    mut changes: FileChanges,
    cancel: &CancelToken,
) -> Result<Indexed, CmdError> {
    let (listed, mut result) = match &given.set {
        FileSet::Command(line) => {
            // A watch rescan can run a command that never exits. Let keyboard quit stop it.
            let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
            let (result, listed) = ned_core::command::args::cancellable(
                &quit,
                command_files(core, root, line, &given.argv, stamps, &mut changes, cancel),
            )
            .await??;
            (listed, result)
        }
        FileSet::Project | FileSet::Paths(_) => {
            let paths = match &given.set {
                FileSet::Paths(paths) => Arc::clone(paths),
                _ => {
                    let names = project_files(core, root, false, cancel).await?;
                    let dir = root.to_path_buf();
                    core.services()
                        .cpu
                        .run(Prio::Background, cancel.clone(), move |_| {
                            names
                                .into_iter()
                                .map(|name| join_reported(&dir, &name))
                                .collect::<Arc<[_]>>()
                        })
                        .await?
                }
            };
            let mut result = Indexed::default();
            for batch in paths.chunks(CACHE_BATCH) {
                let parsed =
                    prepare_files(core, batch.to_vec(), stamps, false, None, &mut changes, cancel).await?;
                result.files += parsed.files;
                result.skipped += parsed.skipped;
            }
            let listed = core
                .services()
                .cpu
                .run(Prio::Background, cancel.clone(), move |_| {
                    Deferred::new(paths.iter().cloned().collect())
                })
                .await?;
            (listed, result)
        }
    };
    let snapshot = Arc::clone(stamps);
    let previous = core.read(|r| watched(r.editor(), root).map(|watch| Arc::clone(&watch.ignored)))?;
    let tree = project_tree(root);
    let hub = core.services().watch.clone();
    let sender = core.services().core.clone();
    let (changes, members, ignored) = core
        .services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |tok| {
            changes.removed.extend(
                snapshot
                    .files
                    .read()
                    .keys()
                    .filter(|p| !listed.contains(*p))
                    .cloned(),
            );
            changes.files.retain(|path, _| listed.contains(path));
            let ignored = watch_ignored(&hub, &sender, &tree, &listed, previous.as_deref(), tok)?;
            Ok::<_, CmdError>((changes, Arc::new(listed), Arc::new(ignored)))
        })
        .await??;
    result.changed = !changes.removed.is_empty() || !changes.files.is_empty();
    changes.publish(core, stamps, cancel).await?;
    core.update(|cx| {
        if let Some(watch) = watched_mut(cx.editor(), root) {
            watch.given = given.clone();
            watch.members = members;
            watch.ignored = ignored;
        }
    })?;
    Ok(result)
}

#[derive(Debug, Default)]
enum Pass {
    #[default]
    None,
    /// A path can disappear and reappear in the same batch. A rename contributes both ends.
    Paths {
        paths: Vec<PathBuf>,
        created: Vec<PathBuf>,
        removed: Vec<PathBuf>,
    },
    /// Rescan after lost events and once the watches are in place.
    All,
}

impl Pass {
    /// A tree discovers files. A filtered directory only checks the names it was given.
    fn from_batch(batch: FsBatch, selected: Option<&FxHashSet<PathBuf>>) -> Self {
        if batch.rescan {
            let Some(files) = selected.filter(|files| files.len() <= MAX_CHANGES) else {
                return Self::All;
            };
            return Self::Paths {
                paths: files.iter().cloned().collect(),
                created: Vec::new(),
                removed: Vec::new(),
            };
        }
        // Either end of a paired rename can lie outside the subscription.
        let takes = |path: &Path| selected.is_none_or(|files| files.contains(path));
        let mut paths = Vec::new();
        let mut created = Vec::new();
        let mut removed = Vec::new();
        for change in batch.changes {
            let take = takes(&change.path);
            let appeared = match change.kind {
                ChangeKind::Renamed { from } => {
                    if takes(&from) {
                        removed.push(from.clone());
                        paths.push(from);
                    }
                    true
                }
                ChangeKind::Created => true,
                ChangeKind::Removed => {
                    if take {
                        removed.push(change.path.clone());
                    }
                    false
                }
                ChangeKind::Modified | ChangeKind::Metadata => false,
            };
            if take {
                if appeared && selected.is_none() {
                    created.push(change.path.clone());
                }
                paths.push(change.path);
            }
        }
        Self::Paths {
            paths,
            created,
            removed,
        }
    }

    fn merge(&mut self, other: Pass) {
        *self = match (std::mem::take(self), other) {
            (Pass::All, _) | (_, Pass::All) => Pass::All,
            (Pass::None, other) | (other, Pass::None) => other,
            (
                Pass::Paths {
                    mut paths,
                    mut created,
                    mut removed,
                },
                Pass::Paths {
                    paths: more,
                    created: more_created,
                    removed: more_removed,
                },
            ) => {
                // Bound the queue behind a slow listing as the watch hub bounds one
                // batch. A rename can contribute both the old path and the new one.
                if paths.len() + more.len() > 2 * MAX_CHANGES {
                    Pass::All
                } else {
                    paths.extend(more);
                    created.extend(more_created);
                    removed.extend(more_removed);
                    Pass::Paths {
                        paths,
                        created,
                        removed,
                    }
                }
            }
        };
    }
}

/// A new file can name its language in its first line. A removed directory can hold indexed files.
fn relevant(path: &Path, stamps: &FileStamps, members: &FxHashSet<PathBuf>, discover: bool) -> bool {
    discover || members.contains(path) || subtree(stamps, path).next().is_some()
}

/// A directory that came back may have no events for its old files. Both lists are in path order.
fn recheck_children(stamps: &FileStamps, dirs: &[PathBuf], checked: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut previous = None;
    for dir in dirs {
        if previous.is_none_or(|parent| !dir.starts_with(parent)) {
            paths.extend(
                subtree(stamps, dir)
                    .filter(|p| checked.binary_search(p).is_err())
                    .cloned(),
            );
            previous = Some(dir);
        }
    }
    paths
}

async fn run_pass(core: &AsyncCx, root: &Path, pass: Pass, stamps: &Stamps) -> Result<bool, CmdError> {
    let cancel = CancelToken::detached();
    let Some((given, members)) =
        core.read(|r| watched(r.editor(), root).map(|w| (w.given.clone(), w.members.clone())))?
    else {
        return Ok(false);
    };
    match pass {
        Pass::None => Ok(false),
        Pass::Paths {
            mut paths,
            created,
            removed,
        } => {
            // Filter after the previous pass publishes, so a rename during initial indexing
            // cannot lose the removal of a file or directory that just entered the index.
            let snapshot = Arc::clone(stamps);
            let listed = Arc::clone(&members);
            let dir = root.to_path_buf();
            let project = matches!(given.set, FileSet::Project);
            let command = matches!(given.set, FileSet::Command(_));
            let (mut paths, mut removed) = core
                .services()
                .cpu
                .run(Prio::Background, cancel.clone(), move |_| {
                    paths.sort_unstable();
                    paths.dedup();
                    let created: FxHashSet<_> = created.into_iter().collect();
                    let removed: FxHashSet<_> = removed.into_iter().collect();
                    let stamps = snapshot.files.read();
                    paths.retain(|path| {
                        if !path.starts_with(&dir) {
                            return listed.contains(path);
                        }
                        let discover = project || (command && created.contains(path));
                        relevant(path, &stamps, &listed, discover)
                    });
                    (Deferred::new(paths), removed)
                })
                .await?;
            if paths.is_empty() {
                return Ok(false);
            }
            let mut changes = FileChanges::default();
            let mut done = Indexed::default();
            loop {
                let mut replaced = Vec::new();
                for batch in paths.chunks(CACHE_BATCH) {
                    let result = prepare_files(
                        core,
                        batch.to_vec(),
                        stamps,
                        true,
                        Some(&members),
                        &mut changes,
                        &cancel,
                    )
                    .await?;
                    done.changed |= result.changed;
                    done.outside.extend(result.outside);
                    replaced.extend(result.directories.into_iter().filter(|dir| removed.remove(dir)));
                }
                if replaced.is_empty() {
                    break;
                }
                let snapshot = Arc::clone(stamps);
                paths = core
                    .services()
                    .cpu
                    .run(Prio::Background, cancel.clone(), move |_| {
                        Deferred::new(recheck_children(&snapshot.files.read(), &replaced, &paths))
                    })
                    .await?;
            }
            // A rename can reach us on the old name alone. Only the project listing can
            // admit a new name, including a tracked file under an ignore rule.
            let mut relist = project && !done.outside.is_empty();
            if command && !done.outside.is_empty() {
                let registry = core.read(|r| Arc::clone(languages::languages(r.editor())))?;
                let new: Vec<_> = done.outside.into_iter().collect();
                for batch in new.chunks(CACHE_BATCH) {
                    let paths = batch.iter().cloned().map(|path| (path, None)).collect();
                    let tagged = tagged_languages(core, &registry, paths, &cancel).await?;
                    if !tagged.files.is_empty() {
                        relist = true;
                        break;
                    }
                }
            }
            if relist {
                drop(members);
                let listed = index_listed(core, root, &given, stamps, changes, &cancel).await?;
                return Ok(listed.changed);
            }
            changes.publish(core, stamps, &cancel).await?;
            Ok(done.changed)
        }
        Pass::All => {
            drop(members);
            Ok(
                index_listed(core, root, &given, stamps, FileChanges::default(), &cancel)
                    .await?
                    .changed,
            )
        }
    }
}

/// Only an index command can choose a new disk revision to replace.
#[derive(Clone, Default)]
struct CacheState {
    /// None until we can check the file, or after another writer changed it.
    expect: Option<Expect>,
    /// The last known saved selection, even while the directory is inaccessible.
    saved: Option<FileSet>,
    selection: SelectionSave,
}

#[derive(Clone, Copy, Default)]
enum SelectionSave {
    #[default]
    Clean,
    /// Echo the first save failure only if the requesting frame still has focus.
    Requested(Option<FrameId>),
    /// Retry after a quiet pass too, provided we still know the revision.
    Failed,
}

struct Watch {
    _sub: WatchSub,
    given: Given,
    /// Files in the last successful listing, including those without tags.
    members: Arc<Deferred<FxHashSet<PathBuf>>>,
    /// Filtered watches for members the tree skips.
    ignored: Arc<Ignored>,
    stamps: Stamps,
    running: bool,
    pending: Pass,
    /// Keep explicit saves for a forced read even when a rescan absorbs their events.
    saved_paths: FxHashSet<PathBuf>,
    /// Index commands wait until the running pass and all queued changes finish.
    idle: Rc<Notify>,
    save: Option<TimerId>,
    cache: CacheState,
}

#[derive(Default)]
struct Watched(FxHashMap<PathBuf, Watch>);

fn watched<'e>(ed: &'e Editor, root: &Path) -> Option<&'e Watch> {
    ed.ext.get::<Watched>()?.0.get(root)
}

fn watched_mut<'e>(ed: &'e mut Editor, root: &Path) -> Option<&'e mut Watch> {
    ed.ext.get_mut::<Watched>()?.0.get_mut(root)
}

fn project_tree(root: &Path) -> WatchSpec {
    WatchSpec {
        root: root.to_owned(),
        depth: Depth::Tree {
            ignore: IgnoreFiles::Standard,
            exclude_git_dir: true,
        },
        filter: None,
        debounce: WATCH_DEBOUNCE,
        max_latency: WATCH_LATENCY,
    }
}

fn watch_sink(sender: &CoreSender, root: &Path, selected: Option<Arc<FxHashSet<PathBuf>>>) -> FsSink {
    let sender = sender.clone();
    let at = root.to_owned();
    Arc::new(move |batch| {
        let root = at.clone();
        let pass = Pass::from_batch(batch, selected.as_deref());
        sender.apply("symbols.watch", move |cx| schedule(cx, root, pass));
    })
}

struct ParentWatch {
    files: Arc<FxHashSet<PathBuf>>,
    _sub: WatchSub,
}

type Ignored = FxHashMap<PathBuf, Arc<ParentWatch>>;

/// Reuse unchanged subscriptions so a rescan does not trigger another round of initial batches.
fn watch_ignored(
    hub: &WatchHub,
    sender: &CoreSender,
    tree: &WatchSpec,
    listed: &FxHashSet<PathBuf>,
    previous: Option<&Ignored>,
    cancel: &CancelToken,
) -> Result<Ignored, CmdError> {
    if ned_platform::fs::ssh::is_remote(&tree.root) {
        return Ok(Ignored::default());
    }
    let mut dirs: FxHashMap<PathBuf, FxHashSet<PathBuf>> = FxHashMap::default();
    let paths = listed
        .iter()
        .take_while(|_| !cancel.is_cancelled())
        .map(PathBuf::as_path);
    for path in tree.ignored_files(paths) {
        if let Some(dir) = path.parent() {
            dirs.entry(dir.to_owned()).or_default().insert(path.to_owned());
        }
    }
    cancel.check()?;
    let mut watches = Ignored::default();
    for (dir, paths) in dirs {
        cancel.check()?;
        if let Some(old) = previous.and_then(|w| w.get(&dir))
            && *old.files == paths
        {
            watches.insert(dir, Arc::clone(old));
            continue;
        }
        let files = Arc::new(paths);
        let selected = Arc::clone(&files);
        let spec = WatchSpec {
            root: dir.clone(),
            depth: Depth::Dir,
            filter: Some(Arc::new(move |path| selected.contains(path))),
            ..tree.clone()
        };
        let sink = watch_sink(sender, &tree.root, Some(Arc::clone(&files)));
        let parent = ParentWatch {
            files,
            _sub: hub.subscribe(spec, sink),
        };
        watches.insert(dir, Arc::new(parent));
    }
    Ok(watches)
}

/// Starts watching a new project with its first indexing turn held. Events wait for that pass.
fn watch(cx: &mut Cx<'_>, root: PathBuf, given: Given) -> Stamps {
    let services = cx.services();
    let sink = watch_sink(&services.core, &root, None);
    let stamps = Stamps::default();
    let watch = Watch {
        _sub: services.watch.subscribe(project_tree(&root), sink),
        given,
        members: Arc::new(Deferred::new(FxHashSet::default())),
        ignored: Arc::default(),
        stamps: Arc::clone(&stamps),
        running: true,
        pending: Pass::None,
        saved_paths: FxHashSet::default(),
        idle: Rc::default(),
        save: None,
        cache: CacheState::default(),
    };
    cx.editor().ext.get_or_default::<Watched>().0.insert(root, watch);
    stamps
}

/// A marked project uses an absolute host path. An explicit list can keep the visited spelling.
fn file_saved(cx: &mut Cx<'_>, path: &Path) {
    if cx.editor().ext.get::<Watched>().is_none() {
        return;
    }
    let path = normalize(path);
    let absolute = expanded(cx.editor(), &path);
    if absolute.as_ref() != path.as_path() {
        schedule_saved(cx, &absolute);
    }
    schedule_saved(cx, &path);
}

/// Local tree watches cannot see writes on a host or outside their root.
fn schedule_saved(cx: &mut Cx<'_>, path: &Path) {
    let Some(watches) = cx.editor().ext.get_mut::<Watched>() else {
        return;
    };
    let remote = ned_platform::fs::ssh::is_remote(path);
    let mut ready = Vec::new();
    for (root, watch) in &mut watches.0 {
        if !remote && path.starts_with(root) {
            continue;
        }
        if watch.running {
            watch.saved_paths.insert(path.to_owned());
        } else if watch.members.contains(path) {
            ready.push(root.clone());
        }
    }
    for root in ready {
        schedule(
            cx,
            root,
            Pass::Paths {
                paths: vec![path.to_owned()],
                created: Vec::new(),
                removed: Vec::new(),
            },
        );
    }
}

fn schedule(cx: &mut Cx<'_>, root: PathBuf, pass: Pass) {
    let Some(watch) = watched_mut(cx.editor(), &root) else {
        return;
    };
    if watch.running {
        watch.pending.merge(pass);
        return;
    }
    watch.running = true;
    run_passes(cx, root, pass);
}

fn run_passes(cx: &mut Cx<'_>, root: PathBuf, pass: Pass) {
    let Some(stamps) = watched(cx.editor(), &root).map(|w| Arc::clone(&w.stamps)) else {
        return;
    };
    cx.spawn(TaskScope::Detached, "symbols.reindex", move |core| {
        Box::pin(async move {
            let mut next = pass;
            let mut changed = false;
            loop {
                match run_pass(&core, &root, next, &stamps).await {
                    Ok(pass_changed) => changed |= pass_changed,
                    Err(err) => tracing::debug!(target: "ned_code", "indexing changed files failed: {err}"),
                }
                match core.update(|cx| take_pending(cx, &root)) {
                    Ok(Some(pass)) => next = pass,
                    _ => break,
                }
            }
            let _ = core.update(|cx| {
                if changed
                    || watched(cx.editor(), &root).is_some_and(|w| {
                        matches!(w.cache.selection, SelectionSave::Failed) && w.cache.expect.is_some()
                    })
                {
                    save_soon(cx, &root, SAVE_DEBOUNCE);
                }
            });
        })
    });
}

fn take_pending(cx: &mut Cx<'_>, root: &Path) -> Option<Pass> {
    let watch = watched_mut(cx.editor(), root)?;
    if !watch.saved_paths.is_empty() {
        let paths: Vec<_> = watch
            .saved_paths
            .drain()
            .filter(|path| watch.members.contains(path))
            .collect();
        if !paths.is_empty() {
            return Some(Pass::Paths {
                paths,
                created: Vec::new(),
                removed: Vec::new(),
            });
        }
    }
    match std::mem::take(&mut watch.pending) {
        Pass::None => {
            watch.running = false;
            watch.idle.notify_waiters();
            None
        }
        pass => Some(pass),
    }
}

/// `Ok(false)` means unwatched. `Err` supplies the notification to wait on.
fn begin(cx: &mut Cx<'_>, root: &Path) -> Result<bool, Rc<Notify>> {
    let Some(watch) = watched_mut(cx.editor(), root) else {
        return Ok(false);
    };
    if std::mem::replace(&mut watch.running, true) {
        return Err(Rc::clone(&watch.idle));
    }
    Ok(true)
}

async fn begin_waiting(core: &AsyncCx, root: &Path, cancel: &CancelToken) -> Result<bool, CmdError> {
    loop {
        match core.update(|cx| begin(cx, root))? {
            Ok(marked) => return Ok(marked),
            // The first poll registers the waiter before the core can end the pass.
            Err(idle) => ned_core::command::args::cancellable(cancel, idle.notified()).await?,
        }
    }
}

fn end(cx: &mut Cx<'_>, root: &Path) {
    if let Some(pass) = take_pending(cx, root) {
        run_passes(cx, root.to_path_buf(), pass);
    }
}

fn drop_project(cx: &mut Cx<'_>, root: &Path) -> Option<Stamps> {
    let ed = cx.editor();
    let watch = ed.ext.get_mut::<Watched>()?.0.remove(root)?;
    watch.idle.notify_waiters();
    if let Some(timer) = watch.save {
        ed.timers.cancel(timer);
    }
    Some(watch.stamps)
}

async fn forget_files(core: &AsyncCx, files: Stamps) -> Result<(), CmdError> {
    let index = core.read(|r| SymbolIndex::of(r.editor()))?;
    let locks = publication(core, &files, &CancelToken::never()).await?;
    core.services()
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            let _locks = locks;
            index.replace_files(
                Some(&files.owner),
                files.files.read().keys().map(PathBuf::as_path),
                [],
            );
        })
        .await?;
    Ok(())
}

fn cache_file(ed: &Editor, root: &Path) -> Option<PathBuf> {
    let dirs = ed.ext.get::<Dirs>()?;
    Some(index_cache::path_of(&dirs.cache().join("index"), root))
}

/// A cache file can outlive a watch. Readers, saves and forget share its lock
/// even if a new watch has already been installed.
#[derive(Default)]
struct CacheLocks(FxHashMap<PathBuf, std::rc::Weak<tokio::sync::Mutex<()>>>);

fn cache_lock(ed: &mut Editor, root: &Path) -> Rc<tokio::sync::Mutex<()>> {
    let locks = &mut ed.ext.get_or_default::<CacheLocks>().0;
    if let Some(lock) = locks.get(root).and_then(std::rc::Weak::upgrade) {
        return lock;
    }
    locks.retain(|_, weak| weak.strong_count() > 0);
    let lock = Rc::new(tokio::sync::Mutex::new(()));
    locks.insert(root.to_owned(), Rc::downgrade(&lock));
    lock
}

/// The cache is local even for a project on a host. Retry a busy sibling lock
/// off the I/O pool so a suspended writer cannot occupy a worker.
#[expect(
    clippy::disallowed_types,
    reason = "the core only holds the lock, the I/O pool opens it"
)]
async fn disk_lock(
    core: &AsyncCx,
    file: &Path,
    create: bool,
    cancel: &CancelToken,
) -> Result<Option<std::fs::File>, CmdError> {
    let clock = &core.services().clock;
    let until = clock.now() + Duration::from_secs(5);
    loop {
        let path = index_cache::lock_path(file);
        let result = core
            .services()
            .cpu
            .run(Prio::Io, cancel.clone(), move |_| {
                let lock = match ops::open_append(&path, 0o600) {
                    Err(err) if create && err.kind() == io::ErrorKind::NotFound => {
                        ops::create_dir_all_mode(path.parent().ok_or(err)?, 0o700)?;
                        ops::open_append(&path, 0o600)?
                    }
                    result => result?,
                };
                Ok::<_, io::Error>(ops::try_lock(&lock)?.then_some(lock))
            })
            .await?;
        match result {
            Ok(Some(lock)) => return Ok(Some(lock)),
            Err(err) if !create && err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(CmdError::failed(ErrorKind::of_io(&err), &err)),
            Ok(None) if clock.now() >= until => {
                return Err(CmdError::failed(
                    ErrorKind::Busy,
                    &"Index cache locked by another editor",
                ));
            }
            Ok(None) => {
                ned_core::command::args::cancellable(cancel, clock.sleep(Duration::from_millis(10))).await?
            }
        }
    }
}

/// A failed stat cannot establish that the cache is absent.
async fn read_cache(
    core: &AsyncCx,
    root: &ProjectRoot,
    state: &mut CacheState,
    cancel: &CancelToken,
) -> Result<Option<Deferred<Cache>>, CmdError> {
    let Some(file) = core.read(|r| cache_file(r.editor(), &root.dir))? else {
        return Ok(None);
    };
    let vfs = core.services().vfs.as_ref();
    let stat = ned_core::command::args::cancellable(cancel, vfs.stat(&file)).await?;
    let stat = fs::if_present(stat);
    let expect = stat.as_ref().ok().map(|s| Expect::of(s.as_ref()));
    if expect.is_some() && state.expect == expect && state.saved.is_some() {
        return Ok(None);
    }
    if expect.is_some() {
        state.saved = None;
    }
    state.expect = expect;
    let read = match stat {
        Ok(None) => return Ok(None),
        Ok(Some(stat)) => {
            let read = index_cache::read(vfs, &file, stat.len);
            ned_core::command::args::cancellable(cancel, read).await?
        }
        Err(err) => Err(err),
    };
    let read = match read {
        Ok(bytes) => core
            .services()
            .cpu
            .run(Prio::Background, cancel.clone(), move |_| {
                index_cache::decode(&bytes).map(Deferred::new)
            })
            .await?
            .map_err(|err| err.to_string()),
        Err(err) => Err(err.to_string()),
    };
    let why = match read {
        Ok(cache) if cache.root == root.dir => {
            state.saved = Some(cache.set.clone());
            return Ok(Some(cache));
        }
        Ok(_) => String::from("it is another project's"),
        Err(why) => why,
    };
    let said = format!(
        "Ignored the index cache of Project {} ({}): {why}",
        root.name,
        file.display()
    );
    tracing::info!(target: "ned_code", "{said}");
    core.update(|cx| cx.editor().messages.push(said))?;
    Ok(None)
}

async fn load_cache(
    core: &AsyncCx,
    cache: Deferred<Cache>,
    cancel: &CancelToken,
) -> Result<FileChanges, CmdError> {
    let registry = core.read(|r| Arc::clone(languages::languages(r.editor())))?;
    let detection = registry.detection_fingerprint();
    let mut now: FxHashMap<Arc<str>, (LanguageId, u64)> = FxHashMap::default();
    let mut queries = FxHashMap::default();
    for (name, _) in &cache.languages {
        let Some(id) = registry.by_name(name) else {
            continue;
        };
        if let Some((tags, set)) = fingerprint(core, id, cancel).await? {
            now.insert(Arc::clone(name), (id, index_fingerprint(detection, tags)));
            queries.insert(id, (set, tags));
        }
    }
    Ok(core
        .services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |_| {
            let kept = index_cache::still_current(cache.into_inner(), |name| now.get(name).copied());
            let mut changes = FileChanges::default();
            for (file, language) in kept {
                let stamp = FileStamp {
                    source: file.stamp,
                    language,
                    detection,
                    queries: queries[&language].0.clone(),
                    tags: queries[&language].1,
                };
                changes
                    .files
                    .insert(file.path.to_path_buf(), (stamp, file.symbols));
            }
            changes
        })
        .await?)
}

fn save_soon(cx: &mut Cx<'_>, root: &Path, delay: Duration) {
    let due = cx.services().clock.now() + delay;
    let ed = cx.editor();
    let Some(previous) = watched_mut(ed, root).map(|w| w.save.take()) else {
        return;
    };
    if let Some(previous) = previous {
        ed.timers.cancel(previous);
    }
    let at = root.to_path_buf();
    let timer = ed.timers.add(
        due,
        None,
        Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
            save(cx, &at);
            Ok(Value::Nil)
        })),
    );
    if let Some(watch) = watched_mut(ed, root) {
        watch.save = Some(timer);
    }
}

/// Take the snapshot after any earlier save or selection command has finished.
fn save(cx: &mut Cx<'_>, root: &Path) {
    let ed = cx.editor();
    let Some(watch) = watched_mut(ed, root) else {
        return;
    };
    watch.save = None;
    let origin = Arc::clone(&watch.stamps);
    let lock = cache_lock(ed, root);
    let root = root.to_path_buf();
    cx.spawn(TaskScope::Detached, "symbols.save", move |core| {
        Box::pin(async move {
            let _writing = lock.lock().await;
            let Ok(Some((file, expect))) = core.read(|r| {
                let ed = r.editor();
                let watch = watched(ed, &root)?;
                if !Arc::ptr_eq(&origin, &watch.stamps) || watch.save.is_some() {
                    return None;
                }
                if watch.cache.expect.is_none()
                    && !matches!(watch.cache.selection, SelectionSave::Requested(_))
                {
                    return None;
                }
                Some((cache_file(ed, &root)?, watch.cache.expect))
            }) else {
                return;
            };
            let written = match expect {
                Some(expect) => write_cache(&core, &root, &file, expect).await,
                None => Err(CmdError::user("Could not verify the saved index")),
            };
            let _ = core.update(|cx| finish_save(cx.editor(), &root, written));
        })
    });
}

async fn write_cache(core: &AsyncCx, root: &Path, file: &Path, expect: Expect) -> Result<Expect, CmdError> {
    let (stamps, set, index, registry) = core.read(|r| {
        let ed = r.editor();
        let watch = watched(ed, root).ok_or(CmdError::Cancelled)?;
        Ok::<_, CmdError>((
            Arc::clone(&watch.stamps),
            watch.given.set.clone(),
            SymbolIndex::of(ed),
            Arc::clone(languages::languages(ed)),
        ))
    })??;
    let at = root.to_owned();
    let cancel = CancelToken::detached();
    let snapshot = Arc::clone(&stamps.publication).lock_owned().await;
    let encoded = core
        .services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |_| {
            let cache = {
                let _snapshot = snapshot;
                cache_of(at, set, &stamps.files.read(), &index, &registry)
            };
            index_cache::encode(&cache)
        })
        .await?;
    let _guard = disk_lock(core, file, true, &cancel).await?;
    let vfs = core.services().vfs.as_ref();
    let Some(bytes) = encoded else {
        // An unrepresentable selection can retire only the set it replaced.
        let stat = fs::if_present(vfs.stat(file).await).map_err(cache_error)?;
        if Expect::of(stat.as_ref()) != expect {
            return Err(cache_error(fs::ChangedOnDisk.into()));
        }
        remove_cache(core, file).await?;
        return Ok(Expect::Absent);
    };
    let request = SaveRequest {
        expect,
        new_file_mode: Some(0o600),
        replace_protected: true,
        ..SaveRequest::default()
    };
    let saved = vfs
        .save(file, Bytes::from(bytes), &request)
        .await
        .map_err(cache_error)?;
    Ok(Expect::Present((&saved.stat).into()))
}

fn cache_error(err: io::Error) -> CmdError {
    if fs::not_as_expected(&err) {
        CmdError::failed(ErrorKind::Conflict, &fs::ChangedOnDisk)
    } else {
        CmdError::failed(ErrorKind::of_io(&err), &err)
    }
}

fn finish_save(ed: &mut Editor, root: &Path, written: Result<Expect, CmdError>) {
    let Some(watch) = watched_mut(ed, root) else {
        return;
    };
    match written {
        Ok(expect) => {
            watch.cache = CacheState {
                expect: Some(expect),
                saved: matches!(expect, Expect::Present(_)).then(|| watch.given.set.clone()),
                ..CacheState::default()
            };
        }
        Err(err) => {
            if err.kind() == ErrorKind::Conflict {
                watch.cache.expect = None;
                watch.cache.saved = None;
            }
            tracing::info!(target: "ned_code", "the index of {} was not saved: {err}", root.display());
            let SelectionSave::Requested(frame) = watch.cache.selection else {
                return;
            };
            watch.cache.selection = SelectionSave::Failed;
            let message = format!(
                "The new file selection was not saved for {}. Reloading after restart may use the old selection. {err}",
                root.display()
            );
            prompt::messages::record(ed, prompt::messages::ErrorEntry::new("index", &message));
            let text: Arc<str> = format!("index: {message}").into();
            ed.messages.push_as(Arc::clone(&text), Severity::Error);
            if frame.is_some() && ed.focused_frame() == frame {
                ed.echo_progress(text);
            }
        }
    }
}

fn cache_of(
    root: PathBuf,
    set: FileSet,
    stamps: &FileStamps,
    index: &SymbolIndex,
    registry: &Languages,
) -> Cache {
    let mut languages: Vec<(Arc<str>, u64)> = Vec::new();
    let mut numbers = FxHashMap::default();
    let mut files = Vec::with_capacity(stamps.len());
    for (path, stamp) in stamps {
        let Some((id, symbols)) = index.file(path, Some(stamp.source)) else {
            continue;
        };
        if stamp.language != id {
            continue;
        }
        let key = index_fingerprint(stamp.detection, stamp.tags);
        let number = *numbers.entry((id, key)).or_insert_with(|| {
            let name = registry.get(id)?.name.clone();
            languages.push((name, key));
            Some(languages.len() - 1)
        });
        if let Some(language) = number {
            files.push(CachedFile {
                path: Arc::from(path.as_path()),
                stamp: stamp.source,
                language,
                symbols,
            });
        }
    }
    Cache {
        root,
        set,
        languages,
        files,
    }
}

struct Report {
    loaded: Option<usize>,
    parsed: usize,
    skipped: usize,
    files: usize,
    definitions: usize,
}

impl Report {
    fn message(&self, name: &str) -> String {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let mut message = match self.loaded {
            Some(loaded) => format!(
                "Loaded {loaded} file{} of Project {name} from the cache, {} reparsed",
                plural(loaded),
                self.parsed
            ),
            None => format!(
                "Indexed {} file{} of Project {name} ({} definition{})",
                self.files,
                plural(self.files),
                self.definitions,
                plural(self.definitions)
            ),
        };
        if self.skipped != 0 {
            message.push_str(&format!(
                ". Could not index {} file{}. Check the encoding or split oversized files",
                self.skipped,
                plural(self.skipped)
            ));
        }
        message
    }
}

/// Releases the project turn even when the task awaiting a replacement is dropped.
struct IndexTurn<'a> {
    core: &'a AsyncCx,
    root: &'a Path,
    existing: bool,
    finished: bool,
}

impl Drop for IndexTurn<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let existing = self.existing;
            let root = self.root.to_owned();
            self.core.services().core.apply("symbols.end_index", move |cx| {
                if existing {
                    end(cx, &root);
                } else {
                    drop_project(cx, &root);
                }
            });
        }
    }
}

/// Without `set`, prefer this session's selection over the one on disk.
async fn index_project(
    core: &AsyncCx,
    buffer: BufferId,
    root: &ProjectRoot,
    set: Option<FileSet>,
    cancel: &CancelToken,
) -> Result<Report, CmdError> {
    let _interrupt = core.keep_interruptible(cancel);
    let _activity = ned_core::redisplay::modeline::running(core, "index.files", "Index")?;
    core.update(|cx| {
        cx.editor().message(format!(
            "Indexing Project {}… \\[keyboard.quit_dwim] stops indexing",
            root.name
        ))
    })?;
    let frame = core.invocation().map(|inv| inv.frame);
    let lock = core.update(|cx| cache_lock(cx.editor(), &root.dir))?;
    let _selecting = ned_core::command::args::cancellable(cancel, lock.lock()).await?;
    let existing = begin_waiting(core, &root.dir, cancel).await?;
    let mut turn = IndexTurn {
        core,
        root: &root.dir,
        existing,
        finished: !existing,
    };
    let (known, mut state) = core.read(|r| {
        watched(r.editor(), &root.dir)
            .map(|w| (Some(w.given.set.clone()), w.cache.clone()))
            .unwrap_or_default()
    })?;
    let choosing = set.is_some() || matches!(state.selection, SelectionSave::Failed);
    let cache = if !existing || choosing {
        read_cache(core, root, &mut state, cancel)
            .await?
            .filter(|_| !existing)
    } else {
        None
    };
    let set = set
        .or(known)
        .or_else(|| state.saved.clone())
        .ok_or_else(|| CmdError::user(format!("Project {} has no index to reload", root.name)))?;
    if choosing {
        let changed = match (&set, &state.saved) {
            (FileSet::Paths(paths), Some(FileSet::Paths(saved))) if paths.len() > CACHE_BATCH => {
                let (paths, saved) = (Arc::clone(paths), Arc::clone(saved));
                core.services()
                    .cpu
                    .run(Prio::Background, cancel.clone(), move |_| paths != saved)
                    .await?
            }
            _ => state.saved.as_ref() != Some(&set),
        };
        state.selection = if changed {
            SelectionSave::Requested(frame)
        } else {
            SelectionSave::Clean
        };
    }
    let given = Given::new(core, buffer, set)?;
    let stamps = core.update(|cx| match watched(cx.editor(), &root.dir) {
        Some(watch) => Arc::clone(&watch.stamps),
        None => watch(cx, root.dir.clone(), given.clone()),
    })?;
    turn.finished = false;
    let (changes, loaded) = match cache {
        Some(cache) => {
            let changes = load_cache(core, cache, cancel).await?;
            let loaded = changes.files.len();
            (changes, Some(loaded))
        }
        None => (FileChanges::default(), None),
    };
    let indexed = index_listed(core, &root.dir, &given, &stamps, changes, cancel).await?;
    core.update(|cx| {
        if let Some(watch) = watched_mut(cx.editor(), &root.dir) {
            watch.cache = state;
        }
        end(cx, &root.dir);
        save_soon(cx, &root.dir, Duration::ZERO);
    })?;
    turn.finished = true;
    let index = core.read(|r| SymbolIndex::of(r.editor()))?;
    let snapshot = stamps;
    let (files, definitions) = core
        .services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |_| {
            let stamps = snapshot.files.read();
            let mut paths = stamps.keys().map(PathBuf::as_path);
            let (mut files, mut definitions) = (0, 0);
            while paths.len() > 0 {
                let (n, symbols) = index.count(paths.by_ref().take(CACHE_BATCH));
                files += n;
                definitions += symbols;
            }
            (files, definitions)
        })
        .await?;
    Ok(Report {
        loaded,
        parsed: indexed.files,
        skipped: indexed.skipped,
        files,
        definitions,
    })
}

/// The caller must hold the cache's sibling lock through deletion.
async fn remove_cache(core: &AsyncCx, file: &Path) -> Result<bool, CmdError> {
    fs::if_present(core.services().vfs.remove_file(file).await)
        .map(|removed| removed.is_some())
        .map_err(|err| CmdError::user(format!("{}: {err}", file.display())))
}

/// Wait for a running pass and remove the cache before giving up the in-memory index.
async fn forget(core: &AsyncCx, root: &Path, cancel: &CancelToken) -> Result<bool, CmdError> {
    let lock = core.update(|cx| cache_lock(cx.editor(), root))?;
    let _forgetting = ned_core::command::args::cancellable(cancel, lock.lock()).await?;
    let existing = begin_waiting(core, root, cancel).await?;
    let mut turn = IndexTurn {
        core,
        root,
        existing,
        finished: !existing,
    };
    let deleted = if let Some(file) = core.read(|r| cache_file(r.editor(), root))? {
        let guard = disk_lock(core, &file, false, cancel).await?;
        cancel.check()?;
        guard.is_some() && remove_cache(core, &file).await?
    } else {
        false
    };
    let dropped = core.update(|cx| drop_project(cx, root))?;
    turn.finished = true;
    if let Some(files) = dropped {
        forget_files(core, files).await?;
    }
    Ok(existing || deleted)
}

async fn project_of(core: &AsyncCx, dir: &Path) -> Result<ProjectRoot, CmdError> {
    Ok(match find_root(core, dir).await? {
        Some(root) => root,
        None => {
            let dir = normalize(dir);
            ProjectRoot {
                name: dir_name(&dir),
                dir,
            }
        }
    })
}

/// Include files added by `index.files` even outside the project root.
pub(crate) async fn project_definitions(
    core: &AsyncCx,
    origin: BufferId,
    name: &str,
    ask_feeder: bool,
    cancel: &CancelToken,
) -> Result<ned_base::Deferred<Vec<Symbol>>, CmdError> {
    let dir = core
        .read(|r| r.editor().buffers.get(origin).map(|b| b.dir.clone()))?
        .ok_or_else(|| CmdError::user("No such buffer"))?;
    let _ = ned_core::command::args::cancellable(cancel, find_root(core, &dir)).await??;
    let indexed = |stamps: Option<&Stamps>, path: &Path| {
        stamps.is_some_and(|s| s.files.read_recursive().contains_key(path))
    };
    let (index, stamps, buffers) = core.read(|r| {
        let ed = r.editor();
        let root = IndexedMember::root(ed, &dir);
        let stamps = root
            .as_ref()
            .and_then(|r| watched(ed, &r.dir))
            .map(|w| Arc::clone(&w.stamps));
        let buffers: FxHashMap<_, _> = {
            let members = root
                .as_ref()
                .map(|r| IndexedMember::buffers(ed, &r.dir, |path| indexed(stamps.as_ref(), path)));
            ed.buffers
                .iter()
                .filter(|(id, _)| {
                    *id == origin || members.as_ref().is_none_or(|member| member(*id).is_some())
                })
                .map(|(id, b)| (id, (b.file.as_ref().map(|f| f.path.clone()), b.dir.clone())))
                .collect()
        };
        (SymbolIndex::of(ed), stamps, buffers)
    })?;
    let refresh = symbol_index::refresh_lookup(core, origin, buffers.keys().copied(), ask_feeder);
    ned_core::command::args::cancellable(cancel, refresh).await??;
    let name = name.to_owned();
    Ok(core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            let file = buffers.get(&origin).and_then(|(file, _)| file.as_deref());
            let dir = file.and_then(Path::parent).unwrap_or(&dir);
            let mut found = index.definitions(&name);
            found.retain(|symbol| match &symbol.at {
                SymbolAt::File { path, .. } => indexed(stamps.as_ref(), path),
                SymbolAt::Buffer { buffer, .. } => buffers.contains_key(buffer),
            });
            // Stable within each group, including the index's buffer-before-file order.
            found.sort_by_cached_key(|symbol| match &symbol.at {
                SymbolAt::File { path, .. } => (Some(path.as_ref()) != file, path.parent() != Some(dir)),
                SymbolAt::Buffer { buffer, .. } => {
                    let (path, home) = &buffers[buffer];
                    (
                        *buffer != origin,
                        path.as_deref().and_then(Path::parent).unwrap_or(home) != dir,
                    )
                }
            });
            ned_base::Deferred::new(found)
        })
        .await?)
}

fn invocation_dir(core: &AsyncCx, inv: &Invocation) -> Result<PathBuf, CmdError> {
    Ok(core.read(|r| ned_core::view::buffer_dir(r.editor(), inv.view))?)
}

fn index_git_files(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let dir = invocation_dir(&core, &inv)?;
        let root = find_root(&core, &dir)
            .await?
            .ok_or_else(|| CmdError::user("Not in a project"))?;
        let report = index_project(&core, inv.buffer, &root, Some(FileSet::Project), &inv.cancel).await?;
        core.update(|cx| cx.editor().message(report.message(&root.name)))?;
        Ok(())
    })
}

fn requested(args: &Args) -> (Option<FileSet>, Option<PathBuf>) {
    let text = |value: &Value| match value {
        Value::Str(text) => Some(Arc::clone(text)),
        _ => None,
    };
    match args.get(0) {
        Some(ArgValue::Text(line) | ArgValue::Value(Value::Str(line))) => {
            (Some(FileSet::Command(Arc::clone(line))), None)
        }
        Some(ArgValue::Value(Value::Map(table))) => {
            let dir = table.get("dir").and_then(text).map(|dir| PathBuf::from(&*dir));
            let set = match (table.get("command").and_then(text), table.get("paths")) {
                (Some(line), _) => Some(FileSet::Command(line)),
                (None, Some(Value::List(paths))) => Some(FileSet::Paths(
                    paths
                        .iter()
                        .filter_map(text)
                        .map(|p| PathBuf::from(&*p))
                        .collect(),
                )),
                _ => None,
            };
            (set, dir)
        }
        _ => (None, None),
    }
}

async fn read_command(core: &AsyncCx, inv: &Invocation, root: &ProjectRoot) -> Result<Arc<str>, CmdError> {
    let initial = core.read(|r| {
        let ed = r.editor();
        match watched(ed, &root.dir).map(|w| &w.given.set) {
            Some(FileSet::Command(line)) => Arc::clone(line),
            _ => {
                let dir = job_dir(&root.dir);
                Arc::from(fd_command_line(ed, &r.services().env, inv.buffer, &dir))
            }
        }
    })?;
    let spec = ArgSpec::Text {
        prompt: Arc::from(format!("Index files from command (Project {}): ", root.name)),
        history: Some(Arc::from(HISTORY)),
        initial: Initial::Text(initial),
    };
    match prompt::ask_with_map(core, Asker::of(inv), &spec, None, SHELL_MAP).await? {
        ArgValue::Text(line) if !line.trim().is_empty() => Ok(line),
        _ => Err(CmdError::user("No command given")),
    }
}

fn index_listed_files(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (set, dir) = requested(&args);
        let dir = match dir {
            Some(dir) => dir,
            None => invocation_dir(&core, &inv)?,
        };
        let root = project_of(&core, &dir).await?;
        let set = match set {
            // Resolve paths from the project root, just like names printed by a listing command.
            Some(FileSet::Paths(ref paths)) => FileSet::Paths(
                paths
                    .iter()
                    .map(|path| normalize(&join_reported(&root.dir, path)))
                    .collect(),
            ),
            Some(set) => set,
            None => FileSet::Command(read_command(&core, &inv, &root).await?),
        };
        let report = index_project(&core, inv.buffer, &root, Some(set), &inv.cancel).await?;
        core.update(|cx| cx.editor().message(report.message(&root.name)))?;
        Ok(())
    })
}

fn index_reload(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let root = project_of(&core, &invocation_dir(&core, &inv)?).await?;
        let report = index_project(&core, inv.buffer, &root, None, &inv.cancel).await?;
        core.update(|cx| cx.editor().message(report.message(&root.name)))?;
        Ok(())
    })
}

fn index_forget(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let root = project_of(&core, &invocation_dir(&core, &inv)?).await?;
        if !forget(&core, &root.dir, &inv.cancel).await? {
            return Err(CmdError::user(format!("Project {} has no index", root.name)));
        }
        core.update(|cx| {
            cx.editor()
                .message(format!("Forgot the index of Project {}", root.name))
        })?;
        Ok(())
    })
}

/// A workspace symbol can have just a URI. In that case jump to the start of the file.
fn workspace_items<'a>(
    answer: &'a WorkspaceSymbolResponse,
    moves: &'a Moves,
    encoding: PositionEncoding,
    dir: &'a Path,
    faces: &'a ItemFaces,
) -> Box<dyn Iterator<Item = Candidate> + 'a> {
    let item =
        move |name: &str, kind, container: Option<&str>, uri: &lsp_types::Uri, range: lsp_types::Range| {
            let path = Uri::from(uri).to_file_path()?;
            let range = moves.range(&path, encoding, range)?;
            let file = ned_platform::path::shown(path.strip_prefix(dir).unwrap_or(&path));
            let line = range.start.line.saturating_add(1);
            let detail = match container {
                Some(container) if !container.is_empty() => format!("{container}  {file}:{line}"),
                _ => format!("{file}:{line}"),
            };
            Some(
                faces
                    .candidate(name, &kind_name(kind), &detail)
                    .with_target(Target::Location {
                        file: FileRef::Path(path),
                        at: attach::loc_pos(range.start, encoding),
                        end: Some(attach::loc_pos(range.end, encoding)),
                    }),
            )
        };
    match answer {
        WorkspaceSymbolResponse::Flat(symbols) => Box::new(symbols.iter().filter_map(move |s| {
            item(
                &s.name,
                s.kind,
                s.container_name.as_deref(),
                &s.location.uri,
                s.location.range,
            )
        })),
        WorkspaceSymbolResponse::Nested(symbols) => Box::new(symbols.iter().filter_map(move |s| {
            let (uri, range) = match &s.location {
                OneOf::Left(location) => (&location.uri, location.range),
                OneOf::Right(location) => (&location.uri, lsp_types::Range::default()),
            };
            item(&s.name, s.kind, s.container_name.as_deref(), uri, range)
        })),
    }
}

/// Workspace symbol requests stay on the server of the buffer that opened the picker.
#[derive(Clone)]
struct WorkspaceSymbols {
    server: ServerHandle,
    encoding: PositionEncoding,
    faces: ItemFaces,
}

impl WorkspaceSymbols {
    async fn search(self, core: &AsyncCx, req: SourceRequest, sink: CandidateSink) -> CmdResult {
        let params = lsp_types::WorkspaceSymbolParams {
            query: req.input.to_string(),
            ..Default::default()
        };
        let (answer, asked) =
            moved::ask::<req::WorkspaceSymbolRequest>(core, &self.server, params, &req.cancel).await?;
        if let Some(answer) = answer {
            let moves = core.update(|cx| asked.moves(cx.editor()))?;
            core.services()
                .cpu
                .run(Prio::Interactive, req.cancel, move |cancel| {
                    let mut rows = workspace_items(&answer, &moves, self.encoding, &req.dir, &self.faces);
                    while !cancel.is_cancelled() {
                        let batch: Vec<_> = rows.by_ref().take(BatchLimits::ITEMS.max_weight).collect();
                        if batch.is_empty() || sink.push_blocking(CandidateBatch(batch)).is_err() {
                            break;
                        }
                    }
                })
                .await?;
        }
        Ok(())
    }
}

impl Source for WorkspaceSymbols {
    fn name(&self) -> &str {
        "workspace-symbols"
    }

    fn category(&self) -> Category {
        Category::Location
    }

    fn literal_query(&self) -> bool {
        true
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> CmdResult {
        let source = self.clone();
        cx.spawn(TaskScope::Detached, "symbol.search", move |core| {
            Box::pin(async move {
                let cancel = req.cancel.clone();
                if let Err(err) = source.search(&core, req, sink).await
                    && !cancel.is_cancelled()
                {
                    session::report(
                        &core.services().core,
                        &cancel,
                        SearchReport::Failed(err.to_string()),
                    );
                }
            })
        });
        Ok(())
    }
}

fn workspace_symbols(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let Prepared { server, encoding, .. } = attach::prepare(&core, inv.buffer, &inv.cancel).await?;
        if !server
            .capabilities()
            .is_some_and(|caps| provider_enabled(caps.workspace_symbol_provider.as_ref()))
        {
            return Err(CmdError::user(format!(
                "{} finds no workspace symbols",
                server.name()
            )));
        }
        let initial = match args.get(0) {
            Some(ArgValue::Text(pattern) | ArgValue::Value(Value::Str(pattern))) => {
                Initial::Text(Arc::clone(pattern))
            }
            _ => Initial::Empty,
        };
        let dir = server.root().to_path_buf();
        // From a window that keeps its buffer (the dir side tree) the previews go to the main window.
        let (faces, preview_view) = core.update(|cx| {
            let ed = cx.editor();
            (
                ItemFaces::of(ed),
                ned_core::view::side::kept(ed, inv.view).unwrap_or(inv.view),
            )
        })?;
        let source = WorkspaceSymbols {
            server,
            encoding,
            faces,
        };
        let spec = SessionSpec {
            typed_initial: matches!(initial, Initial::Text(_)),
            initial,
            dir: Some(dir),
            icons: true,
            require_match: true,
            starts_unselected: true,
            sort: SortOrder::Store,
            history: Some(Arc::from("xref-apropos")),
            preview: Some(symbol_picker::preview(preview_view)),
            ..SessionSpec::new("Workspace symbol: ", Rc::new(source))
        };
        match session::pick(&core, Asker::of(&inv), spec).await? {
            Choice::Candidate(Candidate {
                target: Some(target), ..
            }) => definitions::jump(&core, &inv, &target).await,
            _ => Ok(()),
        }
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(OnFileSaved(file_saved));
    reg.extension(IndexedMember {
        nearest: |ed, dir| {
            let watches = ed.ext.get::<Watched>()?;
            normalize(dir)
                .ancestors()
                .find(|dir| watches.0.contains_key(*dir))
                .map(Path::to_path_buf)
        },
        contains: |ed, root, path| {
            watched(ed, root).map_or_else(
                || path.starts_with(root),
                |w| w.stamps.files.read_recursive().contains_key(path),
            )
        },
    });
    symbol_index::define_feeder(reg, Rc::new(LspSymbols))?;
    reg.command(CommandDef::anywhere(
        "index.git_files",
        "Index the definitions of every file of the project, as if each were visited, and keep them current.",
        Handler::Async(index_git_files),
    ))?;
    reg.command(CommandDef::anywhere(
        "index.files",
        "Index the definitions of the files a shell command lists (fd's by default), and keep them current.",
        Handler::Async(index_listed_files),
    ))?;
    reg.command(CommandDef::anywhere(
        "index.reload",
        "Index the project again from the files it was given, loading its cache first.",
        Handler::Async(index_reload),
    ))?;
    reg.command(CommandDef::anywhere(
        "index.forget",
        "Drop the index of the project's files and delete its cache.",
        Handler::Async(index_forget),
    ))?;
    reg.command(CommandDef::anywhere(
        "symbol.search",
        "Search the language server's workspace symbols as you type and jump to the one you choose.",
        Handler::Async(workspace_symbols),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unopened_files_use_the_decoded_head_even_with_a_name_only_cache() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let header = h.path("Widget.h");
        let script = h.path("bin/tool");
        h.fixture()
            .write("Widget.h", "\u{feff}#pragma once\nclass Widget {};\n")
            .unwrap();
        h.fixture()
            .write("bin/tool", "#!/usr/bin/python3\ndef run_tool():\n    pass\n")
            .unwrap();
        let root = h.path("");
        h.run("index files", move |core| async move {
            let cancel = CancelToken::detached();
            let registry = core
                .read(|r| Arc::clone(languages::languages(r.editor())))
                .unwrap();
            let c = registry.by_name("c").unwrap();
            let ready = tagged(&core, c, &cancel).await.unwrap().unwrap().ready;
            let old = ready.queries.fingerprint(QueryKind::Tags).unwrap();
            let cache = Cache {
                root,
                set: FileSet::Project,
                languages: vec![(Arc::from("c"), old)],
                files: vec![CachedFile {
                    path: Arc::from(header.as_path()),
                    stamp: Stamp::of(&core.services().vfs.stat(&header).await.unwrap()),
                    language: 0,
                    symbols: Arc::from([]),
                }],
            };
            let mut changes = load_cache(&core, Deferred::new(cache), &cancel).await.unwrap();
            assert!(changes.files.is_empty(), "the old C classification expired");
            prepare_files(
                &core,
                vec![header.clone(), script.clone()],
                &Stamps::default(),
                false,
                None,
                &mut changes,
                &cancel,
            )
            .await
            .unwrap();
            for (path, language, name) in [(header, "cpp", "Widget"), (script, "python", "run_tool")] {
                let (stamp, symbols) = &changes.files[&path];
                assert_eq!(Some(stamp.language), registry.by_name(language));
                assert!(symbols.iter().any(|symbol| &*symbol.name == name));
            }
        })
        .unwrap();
    }

    #[test]
    fn undecodable_headers_count_only_recognized_or_previously_indexed_sources() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let paths = ["bad.rs", "old.unknown", "other.unknown"].map(|name| h.path(name));
        h.run("invalid headers", move |core| async move {
            for path in &paths {
                core.services()
                    .vfs
                    .write_new(path, Bytes::from_static(b"bad\xff"), 0o644)
                    .await
                    .unwrap();
            }
            let stamps = Stamps::default();
            let previous = paths[1].clone();
            stamps.files.write().insert(previous.clone(), test_stamp());
            let mut changes = FileChanges::default();
            let indexed = prepare_files(
                &core,
                paths.into(),
                &stamps,
                true,
                None,
                &mut changes,
                &CancelToken::never(),
            )
            .await
            .unwrap();
            assert_eq!(indexed.skipped, 2);
            assert!(changes.removed.contains(&previous));
        })
        .unwrap();
    }

    #[test]
    fn an_over_budget_stat_prevents_the_full_source_read() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let path = h.path("generated.rs");
        h.fixture().write("generated.rs", "fn generated() {}\n").unwrap();
        h.run("oversized source", move |core| async move {
            let cancel = CancelToken::never();
            let registry = core
                .read(|r| Arc::clone(languages::languages(r.editor())))
                .unwrap();
            let tagged = tagged_languages(&core, &registry, vec![(path.clone(), None)], &cancel)
                .await
                .unwrap();
            let mut file = tagged.files.into_iter().next().unwrap();
            // A full read would return a small, parseable file.
            file.bytes = None;
            let input = FileInput {
                stamp: Stamp::of(&Default::default()),
                len: state::auto_tree_max(file.tree_bytes_per_byte, 0) as u64 + 1,
            };
            let inputs = [(path, input)].into_iter().collect();
            let parsed = parse_batch(&core, vec![file], &inputs, Arc::new(tagged.prepared), &cancel)
                .await
                .unwrap();
            assert!(parsed[0].3.is_none());
        })
        .unwrap();
    }

    #[test]
    fn only_changed_bytes_need_language_detection_on_a_coarse_clock() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write("a.c", "alpha").unwrap();
        h.fixture().write("b.c", "bravo").unwrap();
        let files = [h.path("a.c"), h.path("b.c")];
        h.run("verify contents", move |core| async move {
            let stamp = Stamp::of(&Default::default());
            let mut read = files
                .iter()
                .map(|p| (p.clone(), FileInput { stamp, len: 5 }))
                .collect();
            let old = files
                .iter()
                .map(|p| (p.clone(), stamp.with_bytes(b"alpha")))
                .collect();
            let mut changes = FileChanges::default();
            let heads = check_contents(&core, &mut read, old, &mut changes, &CancelToken::detached())
                .await
                .unwrap();
            assert_eq!(read.len(), 1);
            assert!(read.contains_key(&files[1]));
            assert_eq!(heads[&files[1]], (Bytes::from_static(b"bravo"), false));
        })
        .unwrap();
    }

    #[test]
    fn a_full_pass_checks_both_detection_and_the_tags_query() {
        for (name, pattern) in [("c", "*.c"), ("other", "lib.c")] {
            let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
            h.fixture()
                .write("lib.c", "int alpha(void) { return 1; }\n")
                .unwrap();
            let root = h.path("");
            let given = Given {
                set: FileSet::Paths(Arc::from([h.path("lib.c")])),
                argv: Rc::from([]),
            };
            h.run("reload index", move |core| async move {
                let stamps = core.update(|cx| watch(cx, root.clone(), given)).unwrap();
                let index = core.read(|r| SymbolIndex::of(r.editor())).unwrap();
                run_pass(&core, &root, Pass::All, &stamps).await.unwrap();
                assert_eq!(index.definitions("alpha").len(), 1);
                let cached = core
                    .read(|r| {
                        cache_of(
                            root.clone(),
                            FileSet::Project,
                            &stamps.files.read(),
                            &index,
                            languages::languages(r.editor()),
                        )
                    })
                    .unwrap();
                assert_eq!(cached.files.len(), 1);
                core.update(|cx| {
                    let ed = cx.editor();
                    let manifest = format!("files = ['{pattern}']\n[grammar]\nname = 'c'");
                    let (registry, id) =
                        languages::define(languages::languages(ed), name, &manifest, &Default::default())
                            .unwrap();
                    let unit = ed.units.open("test");
                    let mut reg = Registrar::new(ed, unit, ned_core::registry::OwnerClass::User);
                    languages::install_definition(&mut reg, registry, id);
                })
                .unwrap();
                run_pass(&core, &root, Pass::All, &stamps).await.unwrap();
                assert!(index.definitions("alpha").is_empty());
                let loaded = load_cache(&core, Deferred::new(cached), &CancelToken::detached())
                    .await
                    .unwrap();
                assert!(loaded.files.is_empty());
            })
            .unwrap();
        }
    }

    #[test]
    fn replacing_a_selection_releases_the_ignored_parent_watch() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write(".ignore", "generated/\n").unwrap();
        h.fixture().write("generated/a.rs", "fn a() {}\n").unwrap();
        h.fixture().write("generated/b.rs", "fn b() {}\n").unwrap();
        h.fixture().write("src/c.rs", "fn c() {}\n").unwrap();
        let root = h.path("");
        h.run("index selection", move |core| async move {
            let select = |paths: &[&str]| Given {
                set: FileSet::Paths(paths.iter().map(|path| root.join(path)).collect()),
                argv: Rc::from([]),
            };
            let first = select(&["generated/a.rs", "generated/b.rs"]);
            let stamps = core.update(|cx| watch(cx, root.clone(), first)).unwrap();
            let hub = &core.services().watch;
            let tree = hub.subscriptions();
            for _ in 0..2 {
                run_pass(&core, &root, Pass::All, &stamps).await.unwrap();
                assert_eq!(hub.subscriptions(), tree + 1, "both files share a watch");
            }
            index_listed(
                &core,
                &root,
                &select(&["src/c.rs"]),
                &stamps,
                FileChanges::default(),
                &CancelToken::detached(),
            )
            .await
            .unwrap();
            assert_eq!(hub.subscriptions(), tree);
            assert!(core.update(|cx| drop_project(cx, &root)).unwrap().is_some());
            assert_eq!(hub.subscriptions(), tree - 1);
        })
        .unwrap();
    }

    fn test_stamp() -> FileStamp {
        FileStamp {
            source: Stamp::of(&Default::default()),
            language: LanguageId(1),
            detection: 0,
            queries: Weak::new(),
            tags: 0,
        }
    }

    #[test]
    fn a_large_source_is_found_on_disk_and_in_a_visit_without_an_index_entry() {
        use ned_core::files::visit::find_noselect;

        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let line = format!("{}\n", " ".repeat(1023));
        let text = format!("{}fn generated() {{}}\n", line.repeat(3072));
        h.fixture().write(".project", "").unwrap();
        h.fixture().write("main.rs", "fn main() {}\n").unwrap();
        h.fixture().write("lib.rs", &text).unwrap();
        let (main, path) = (h.path("main.rs"), h.path("lib.rs"));
        h.run("large source", move |core| async move {
            let cancel = CancelToken::never();
            let mut changes = FileChanges::default();
            prepare_files(
                &core,
                vec![path.clone()],
                &Stamps::default(),
                false,
                None,
                &mut changes,
                &cancel,
            )
            .await
            .unwrap();
            assert!(changes.files[&path].1.iter().any(|s| &*s.name == "generated"));
            // Leave the disk result unpublished so lookup has to refresh the visit.
            let origin = find_noselect(&core, &main, &cancel).await.unwrap();
            let other = find_noselect(&core, &path, &cancel).await.unwrap();
            let found = project_definitions(&core, origin, "generated", false, &cancel)
                .await
                .unwrap();
            assert!(matches!(&found[0].at, SymbolAt::Buffer { buffer, .. } if *buffer == other));
        })
        .unwrap();
    }

    #[test]
    fn only_a_project_that_includes_the_large_visit_refreshes_it() {
        use ned_core::files::visit::find_noselect;

        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let text = format!("fn live() {{}}\n// {}\n", " ".repeat(1 << 20));
        h.fixture().write("a/.project", "").unwrap();
        h.fixture().write("a/main.rs", "fn main() {}\n").unwrap();
        h.fixture().write("b/lib.rs", &text).unwrap();
        let (root, path) = (h.path("a"), h.path("b/lib.rs"));
        h.run("lookup", move |core| async move {
            let cancel = CancelToken::never();
            let origin = find_noselect(&core, &root.join("main.rs"), &cancel)
                .await
                .unwrap();
            let other = find_noselect(&core, &path, &cancel).await.unwrap();
            let index = core.read(|r| SymbolIndex::of(r.editor())).unwrap();
            index.set_file(Arc::from(path.as_path()), LanguageId(1), Arc::from([]));
            let found = project_definitions(&core, origin, "live", false, &cancel)
                .await
                .unwrap();
            assert!(found.is_empty());
            assert!(index.buffer(other).is_none());
            let given = Given {
                set: FileSet::Paths(Arc::from([path.clone()])),
                argv: Rc::from([]),
            };
            let stamps = core.update(|cx| watch(cx, root, given)).unwrap();
            stamps.files.write().insert(path, test_stamp());
            let found = project_definitions(&core, origin, "live", false, &cancel)
                .await
                .unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(
                found[0].at,
                SymbolAt::Buffer {
                    buffer: other,
                    pos: 3
                }
            );
        })
        .unwrap();
    }

    #[test]
    fn a_slow_project_rereads_a_file_published_by_another_project() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write("shared.rs", "fn old() {}\n").unwrap();
        let path = h.path("shared.rs");
        h.run("overlap", move |core| async move {
            let cancel = CancelToken::never();
            let index = core.read(|r| SymbolIndex::of(r.editor())).unwrap();
            let (a, b) = (Stamps::default(), Stamps::default());
            let mut slow = FileChanges::default();
            prepare_files(&core, vec![path.clone()], &a, false, None, &mut slow, &cancel)
                .await
                .unwrap();
            let old = slow.files[&path].0.clone();
            let bytes = Bytes::from(b"fn current() {}\n".to_vec());
            let vfs = &core.services().vfs;
            vfs.save(&path, bytes, &SaveRequest::default()).await.unwrap();
            let mut fast = FileChanges::default();
            prepare_files(&core, vec![path.clone()], &b, true, None, &mut fast, &cancel)
                .await
                .unwrap();
            fast.publish(&core, &b, &cancel).await.unwrap();
            let current = b.files.read()[&path].source;
            let registry = core
                .read(|r| Arc::clone(languages::languages(r.editor())))
                .unwrap();
            let cache = cache_of(
                path.parent().unwrap().to_owned(),
                FileSet::Project,
                &FileStamps::from([(path.clone(), old)]),
                &index,
                &registry,
            );
            assert!(cache.files.is_empty());
            slow.publish(&core, &a, &cancel).await.unwrap();
            assert_eq!(a.files.read()[&path].source, current);
            assert!(index.definitions("old").is_empty());
            assert_eq!(index.definitions("current").len(), 1);
            forget_files(&core, b).await.unwrap();
            assert!(index.file(&path, Some(current)).is_some());
        })
        .unwrap();
    }

    #[test]
    fn a_slow_project_cannot_restore_a_deleted_file() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write("shared.rs", "fn gone() {}\n").unwrap();
        let path = h.path("shared.rs");
        h.run("deletion", move |core| async move {
            let cancel = CancelToken::never();
            let index = core.read(|r| SymbolIndex::of(r.editor())).unwrap();
            let (a, b) = (Stamps::default(), Stamps::default());
            let mut first = FileChanges::default();
            prepare_files(&core, vec![path.clone()], &b, false, None, &mut first, &cancel)
                .await
                .unwrap();
            first.publish(&core, &b, &cancel).await.unwrap();
            let mut slow = FileChanges::default();
            prepare_files(&core, vec![path.clone()], &a, false, None, &mut slow, &cancel)
                .await
                .unwrap();
            assert!(slow.files.contains_key(&path));
            core.services()
                .vfs
                .remove(&path, fs::RemoveOpts::default())
                .await
                .unwrap();
            let mut removal = FileChanges::default();
            removal.remove(path.clone());
            removal.publish(&core, &b, &cancel).await.unwrap();
            slow.publish(&core, &a, &cancel).await.unwrap();
            assert!(!index.has_file(&path));
            assert!(a.files.read().is_empty());
        })
        .unwrap();
    }

    #[test]
    fn cancelling_a_waiting_publication_keeps_the_previous_stamps() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let path = h.path("shared.rs");
        h.run("cancel", move |core| async move {
            let stamps = Stamps::default();
            stamps.files.write().insert(path.clone(), test_stamp());
            let mut removal = FileChanges::default();
            removal.remove(path);
            let other = Stamps::default();
            let held = publication(&core, &other, &CancelToken::never()).await.unwrap();
            let cancel = CancelToken::detached();
            let mut waiting = std::pin::pin!(removal.publish(&core, &stamps, &cancel));
            assert!(futures_util::poll!(waiting.as_mut()).is_pending());
            cancel.cancel();
            assert!(matches!(
                futures_util::poll!(waiting.as_mut()),
                std::task::Poll::Ready(Err(CmdError::Cancelled))
            ));
            drop(held);
            assert_eq!(stamps.files.read().len(), 1);
        })
        .unwrap();
    }

    #[test]
    fn a_delayed_removal_cannot_erase_a_new_overlapping_project() {
        use ned_app::headless::{Harness, HarnessOpts};
        let mut h = Harness::new(HarnessOpts::default()).unwrap();
        let root = h.path("");
        let nested = root.join("src");
        let path = nested.join("shared.rs");
        let start = |cx: &mut Cx<'_>, dir: &Path| {
            watch(
                cx,
                dir.to_owned(),
                Given {
                    set: FileSet::Project,
                    argv: Rc::from([]),
                },
            )
        };
        let a = h.update(|cx| start(cx, &root));
        let index = h.update(|cx| SymbolIndex::of(cx.editor()));
        let publish = |path: &Path| {
            let mut changes = FileChanges::default();
            let symbol = Symbol {
                name: Arc::from("shared"),
                kind: Arc::from("function"),
                container: Arc::from([]),
                at: SymbolAt::File {
                    path: Arc::from(path),
                    pos: 3,
                },
                source: SymbolSource::Indexed,
            };
            changes
                .files
                .insert(path.to_owned(), (test_stamp(), Arc::from([symbol])));
            changes
        };
        h.run("overlap", move |core| async move {
            let cancel = CancelToken::never();
            publish(&path).publish(&core, &a, &cancel).await.unwrap();
            let mut removal = FileChanges::default();
            removal.remove(path.clone());
            let mut delayed = std::pin::pin!(removal.publish(&core, &a, &cancel));
            let held = a.publication.lock().await;
            assert!(futures_util::poll!(delayed.as_mut()).is_pending());
            let b = core.update(|cx| start(cx, &nested)).unwrap();
            publish(&path).publish(&core, &b, &cancel).await.unwrap();
            drop(held);
            delayed.await.unwrap();
            assert_eq!(index.definitions("shared").len(), 1);
            forget_files(&core, b).await.unwrap();
            assert!(index.definitions("shared").is_empty());
        })
        .expect("both publications finished");
    }

    #[test]
    fn absolute_command_output_stays_on_the_host() {
        let root = Path::new("/ssh:user@host:/repo");
        let prefix = RemoteName::parse(root).unwrap().prefix();
        let names = b"/repo/src/../lib.rs\nsrc/main.rs\n/elsewhere/a.rs\n/ssh:user@host:/repo/b.rs";
        let paths = listed_paths(root, Some(&prefix), &mut Vec::new(), names, true, b'\n').unwrap();
        assert_eq!(
            paths,
            [
                "/ssh:user@host:/repo/lib.rs",
                "/ssh:user@host:/repo/src/main.rs",
                "/ssh:user@host:/elsewhere/a.rs",
                "/ssh:user@host:/repo/b.rs",
            ]
            .map(PathBuf::from)
        );
        let sep = listing_separator("fd --print0");
        let names = b"/src/a\nb.rs\0x:notes.rs\0lib/x:notes.rs\0";
        let paths = listed_paths(root, Some(&prefix), &mut Vec::new(), names, false, sep).unwrap();
        assert_eq!(
            paths,
            [
                PathBuf::from("/ssh:user@host:/src/a\nb.rs"),
                PathBuf::from("/ssh:user@host:/repo/x:notes.rs"),
                PathBuf::from("/ssh:user@host:/repo/lib/x:notes.rs"),
            ]
        );
        let names = b"raw-\xff.rs\r\n";
        let paths = listed_paths(root, None, &mut Vec::new(), names, true, b'\n').unwrap();
        assert_eq!(paths, [root.join(host_path_of_bytes(b"raw-\xff.rs"))]);
    }

    #[test]
    fn fd_listing_keeps_line_breaks_even_across_reads() {
        let root = Path::new("/project");
        for command in ["fd --print0 --type file", "fd -0"] {
            let sep = listing_separator(command);
            let mut carry = Vec::new();
            assert!(
                listed_paths(root, None, &mut carry, b"a\n", false, sep)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                listed_paths(root, None, &mut carry, b"b.rs\0c\r\0", false, sep).unwrap(),
                [root.join("a\nb.rs"), root.join("c\r")]
            );
        }
    }

    #[test]
    fn a_save_during_indexing_reaches_each_owner_even_with_a_pending_rescan() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let root = PathBuf::from("/ssh:host:/repo");
        let path = root.join("src/lib.rs");
        let other = h.path("other");
        let local = h.path("");
        let local_file = local.join("local.rs");
        let owners = [(&root, &path), (&other, &path), (&local, &local_file)];
        h.update(|cx| {
            for (dir, file) in owners {
                let given = Given {
                    set: FileSet::Paths(Arc::from([file.clone()])),
                    argv: Rc::from([]),
                };
                watch(cx, dir.clone(), given);
                schedule(cx, dir.clone(), Pass::All);
            }
            let visited = root.join("src/../src/lib.rs");
            file_saved(cx, &visited);
            file_saved(cx, &visited);
            file_saved(cx, &local_file);
            for (dir, file) in owners {
                watched_mut(cx.editor(), dir).unwrap().members =
                    Arc::new(Deferred::new([file.clone()].into_iter().collect()));
                if dir != &local {
                    let Some(Pass::Paths {
                        paths,
                        created,
                        removed,
                    }) = take_pending(cx, dir)
                    else {
                        panic!("expected a forced read for {}", dir.display());
                    };
                    assert_eq!(paths, std::slice::from_ref(&path));
                    assert!(created.is_empty());
                    assert!(removed.is_empty());
                }
                assert!(matches!(take_pending(cx, dir), Some(Pass::All)));
                assert!(take_pending(cx, dir).is_none());
            }
        });
    }

    #[test]
    fn cache_operations_on_the_same_root_are_serialized_across_watches() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let root = h.path("");
        h.update(|cx| {
            let pending = cache_lock(cx.editor(), &root);
            let _writing = pending.try_lock().unwrap();
            assert!(cache_lock(cx.editor(), &root).try_lock().is_err());
            assert!(cache_lock(cx.editor(), &root.join("other")).try_lock().is_ok());
        });
        let target = h.path("bad-cache");
        h.fixture().write("bad-cache/child", "").unwrap();
        h.run("forget cache", move |core| async move {
            assert!(!remove_cache(&core, &target.join("missing")).await.unwrap());
            let error = remove_cache(&core, &target).await.unwrap_err();
            assert!(error.to_string().contains("bad-cache"));
        })
        .unwrap();
    }

    fn index_selection(h: &mut ned_app::headless::Harness, dir: &Path, name: Option<&str>) {
        let root = ProjectRoot {
            dir: dir.to_owned(),
            name: dir_name(dir),
        };
        let set = name.map(|name| FileSet::Paths(Arc::from([root.dir.join(name)])));
        h.run("index selection", move |core| async move {
            index_project(&core, BufferId::default(), &root, set, &CancelToken::detached())
                .await
                .unwrap();
        })
        .unwrap();
    }

    #[test]
    fn a_delayed_save_yields_to_another_editor() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let root = h.path("");
        let file = h.update(|cx| cache_file(cx.editor(), &root).unwrap());
        for forget in [false, true] {
            index_selection(&mut h, &root, Some("chosen.rs"));
            let holder = ops::open_append(&index_cache::lock_path(&file), 0o600).unwrap();
            assert!(ops::try_lock(&holder).unwrap());
            if forget {
                index_selection(&mut h, &root, Some("other.rs"));
                ops::remove_file(&file).unwrap();
            } else {
                h.update(|cx| save_soon(cx, &root, SAVE_DEBOUNCE));
                fs::atomic::save_named(&file, b"another selection", &Default::default()).unwrap();
            }
            drop(holder);
            h.advance(SAVE_DEBOUNCE);
            let target = file.clone();
            h.run("check cache", move |core| async move {
                let bytes = ned_platform::fs::if_present(core.services().vfs.read(&target).await).unwrap();
                assert_eq!(
                    bytes.as_deref(),
                    (!forget).then_some(b"another selection".as_slice())
                );
            })
            .unwrap();
        }
    }

    fn saved_command(root: &Path) -> Vec<u8> {
        index_cache::encode(&Cache {
            root: root.to_owned(),
            set: FileSet::Command(Arc::from("echo old.rs")),
            languages: Vec::new(),
            files: Vec::new(),
        })
        .unwrap()
    }

    #[test]
    fn a_failed_selection_save_is_reported_and_retried_on_a_quiet_pass() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let root = h.path("");
        let file = h.update(|cx| cache_file(cx.editor(), &root).unwrap());
        let blocker = index_cache::lock_path(&file);
        ops::create_dir_all(&blocker).unwrap();
        fs::atomic::save_named(&file, &saved_command(&root), &Default::default()).unwrap();
        index_selection(&mut h, &root, Some("chosen.rs"));
        h.update(|cx| {
            let project = root.to_string_lossy();
            assert!(cx.editor().messages.lines().any(|s| {
                s.contains("file selection") && s.contains(project.as_ref()) && s.contains("was not saved")
            }));
        });
        ops::remove_empty_dir(&blocker).unwrap();
        h.update(|cx| schedule(cx, root.clone(), Pass::All));
        h.advance(SAVE_DEBOUNCE);
        h.run("saved selection", move |core| async move {
            let bytes = core.services().vfs.read(&file).await.unwrap();
            let cache = index_cache::decode(&bytes).unwrap();
            assert_eq!(cache.set, FileSet::Paths(Arc::from([root.join("chosen.rs")])));
        })
        .unwrap();
    }

    #[test]
    fn reload_rechecks_an_inaccessible_cache_before_retrying() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let root = h.path("");
        let file = h.update(|cx| cache_file(cx.editor(), &root).unwrap());
        let dir = file.parent().unwrap();
        ops::create_dir_all(dir.parent().unwrap()).unwrap();
        fs::atomic::save_named(dir, b"blocked", &Default::default()).unwrap();
        index_selection(&mut h, &root, Some("chosen.rs"));
        ops::remove_file(dir).unwrap();
        ops::create_dir_all(dir).unwrap();
        fs::atomic::save_named(&file, &saved_command(&root), &Default::default()).unwrap();
        index_selection(&mut h, &root, None);
        h.run("read replacement", move |core| async move {
            let bytes = core.services().vfs.read(&file).await.unwrap();
            let cache = index_cache::decode(&bytes).unwrap();
            assert_eq!(cache.set, FileSet::Paths(Arc::from([root.join("chosen.rs")])));
        })
        .unwrap();
    }

    #[test]
    fn a_busy_cache_does_not_drop_the_watch_or_hold_an_io_worker() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let root = h.path("");
        index_selection(&mut h, &root, Some("chosen.rs"));
        let file = h.update(|cx| cache_file(cx.editor(), &root).unwrap());
        let holder = ops::open_append(&index_cache::lock_path(&file), 0o600).unwrap();
        assert!(ops::try_lock(&holder).unwrap());
        for expected in [ErrorKind::Cancelled, ErrorKind::Busy] {
            let dir = root.clone();
            let stop = CancelToken::detached();
            let cancel = stop.clone();
            assert!(
                h.run("busy forget", move |core| async move {
                    let err = forget(&core, &dir, &cancel).await.unwrap_err();
                    assert_eq!(err.kind(), expected);
                })
                .is_none()
            );
            if expected == ErrorKind::Cancelled {
                stop.cancel();
                h.advance(Duration::ZERO);
            } else {
                h.advance(Duration::from_secs(5));
            }
            h.update(|cx| assert!(!watched(cx.editor(), &root).unwrap().running));
        }
    }

    #[test]
    fn only_a_new_selection_reports_failure_and_leaves_a_prompt_visible() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let root = h.path("");
        index_selection(&mut h, &root, Some("chosen.rs"));
        let file = h.update(|cx| cache_file(cx.editor(), &root).unwrap());
        let blocker = index_cache::lock_path(&file);
        ops::remove_file(&blocker).unwrap();
        ops::create_dir_all(&blocker).unwrap();
        index_selection(&mut h, &root, Some("chosen.rs"));
        h.update(|cx| {
            let ed = cx.editor();
            assert!(!ed.messages.lines().any(|s| s.contains("was not saved")));
            let frame = ed.focused_frame().unwrap();
            let watch = watched_mut(ed, &root).unwrap();
            watch.cache.selection = SelectionSave::Requested(Some(frame));
            let echo = &mut ed.frames[frame].echo;
            echo.prompts.push(ned_base::PromptId::default());
            echo.message = None;
            finish_save(ed, &root, Err(CmdError::user("disk full")));
            assert!(ed.frames[frame].echo.message.is_none());
            ed.frames[frame].echo.prompts.pop();
            assert!(ed.messages.lines().any(|s| s.contains("disk full")));
        });
    }
}
