// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Snapshot the server's documents and disk files when a workspace edit arrives.
//! Recheck against that snapshot after waiting or prompting, even if a file is now open.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::try_join;
use futures_util::{StreamExt, stream};
use ned_base::{BufferId, CancelToken, Deferred, Prio};
use ned_core::command::args::cancellable;
use ned_core::files::{FileBinding, sync};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::{AsyncCx, CmdError, CmdResult, Editor};
use ned_platform::fs::{FileKind, Stat, Vfs, if_present, ssh};
use rustc_hash::{FxHashMap, FxHashSet};

use super::Asked;
use super::commit::{Edited, Source};
use super::plan::{self, EditedFile, Kind, Name, Names, Operation, Planned, Step, StepError};
use crate::attach::{self, Synced};

const AT_ONCE: usize = 16;

#[derive(Default)]
pub(crate) struct Paths {
    /// The files to read, including the old names of files edited after a move.
    edited: FxHashSet<PathBuf>,
    named: FxHashSet<PathBuf>,
}

impl Paths {
    pub(super) fn add(&mut self, steps: &[Step]) {
        let before = plan::names_before(steps);
        if steps.iter().any(Step::is_operation) {
            self.named.extend(before.keys().cloned());
            self.edited.extend(steps.iter().filter_map(|step| match step {
                Step::Rename { from, .. } | Step::Delete { path: from, .. } => Some(from.clone()),
                _ => None,
            }));
            let named = steps.iter().flat_map(Step::paths).map(Path::to_path_buf);
            self.named.extend(named);
        }
        self.edited.extend(before.into_keys());
    }
}

pub(crate) struct World {
    files: Deferred<FxHashMap<PathBuf, Result<Found, CmdError>>>,
    names: FxHashMap<PathBuf, Result<Name, CmdError>>,
}

enum Found {
    Document(Arc<Document>),
    /// Even an open file uses the disk snapshot if it wasn't a document of this server.
    Disk {
        hash: Option<u128>,
        visitor: Option<(BufferId, Arc<FileBinding>)>,
    },
}

struct Document {
    buffer: BufferId,
    /// The server and the serial of this opening of the document.
    attachment: (u64, u64),
    binding: Arc<FileBinding>,
    disk_hash: Option<u128>,
    /// The text of an edit that names no version.
    base: Synced,
    sent: Vec<Synced>,
}

#[derive(Clone)]
enum Open {
    Document(Arc<Document>),
    /// The document was closed, reopened or rebound since the request.
    Changed,
    Visited(BufferId, Arc<FileBinding>),
}

fn paths_of(binding: &FileBinding) -> impl Iterator<Item = PathBuf> {
    std::iter::once(&binding.path).chain(&binding.canonical).cloned()
}

fn open_files(ed: &Editor, server: u64, asked: &Asked) -> FxHashMap<PathBuf, Open> {
    let mut open = FxHashMap::default();
    for (buffer, b) in ed.buffers.iter() {
        let Some(file) = &b.file else { continue };
        let visited = Open::Visited(buffer, Arc::new(file.clone()));
        for path in paths_of(file) {
            open.entry(path).or_insert_with(|| visited.clone());
        }
    }
    for (&buffer, document) in asked.documents() {
        let attachment = (server, document.serial);
        let same = document.text.revision != attach::Revision::Unmapped
            && attach::attachment(ed, buffer) == Some(attachment)
            && bound(ed, buffer, &document.binding)
            && attach::synced(ed, buffer).is_some_and(|now| {
                now.connection == document.text.connection && now.uri == document.text.uri
            });
        let found = if same {
            Open::Document(Arc::new(Document {
                buffer,
                attachment,
                binding: Arc::new(document.binding.clone()),
                disk_hash: document.disk_hash,
                base: document.text.clone(),
                sent: attach::sent_texts(ed, buffer).cloned().collect(),
            }))
        } else {
            Open::Changed
        };
        open.extend(paths_of(&document.binding).map(|path| (path, found.clone())));
    }
    open
}

pub(super) fn bound(ed: &Editor, buffer: BufferId, binding: &FileBinding) -> bool {
    let file = ed.buffers.get(buffer).and_then(|b| b.file.as_ref());
    file.is_some_and(|file| {
        // The visit may have resolved the real path since.
        file.path == binding.path && (binding.canonical.is_none() || file.canonical == binding.canonical)
    })
}

pub(super) fn target_changed(path: &Path) -> CmdError {
    CmdError::user(format!("The rename target in {} changed", path.display()))
}

fn unchecked(path: &Path, err: &io::Error) -> CmdError {
    CmdError::user(format!("Cannot check {}: {err}", path.display()))
}

pub(super) async fn reading<T>(core: &AsyncCx, read: impl Future<Output = T>) -> Result<T, CmdError> {
    let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
    let text = "Reading the files to edit".to_owned();
    let _reading = RunningActivity::begin_for(core, "lsp.edit", text, Some(&quit))?;
    cancellable(&quit, read).await
}

impl World {
    /// Capture open files before yielding. All ready edits in one reply share this snapshot.
    pub(crate) async fn capture<T: Send + 'static>(
        core: &AsyncCx,
        server: u64,
        asked: Asked,
        alive: &CancelToken,
        parse: impl FnOnce() -> Result<(T, Paths), CmdError> + Send + 'static,
    ) -> Result<(T, Self), CmdError> {
        let mut open = Deferred::new(core.read(|r| open_files(r.editor(), server, &asked))?);
        let pool = &core.services().cpu;
        let parsed = pool.run(Prio::Interactive, alive.clone(), move |_| parse());
        let (parsed, Paths { edited, named }) = parsed.await??;
        let mut files = Deferred::new(FxHashMap::default());
        let mut unread = Vec::new();
        for path in edited {
            match open.get(&path) {
                Some(Open::Document(document)) => {
                    files.insert(path, Ok(Found::Document(Arc::clone(document))));
                }
                Some(Open::Changed) => {
                    let changed = target_changed(&path);
                    files.insert(path, Err(changed));
                }
                Some(Open::Visited(..)) | None => unread.push(path),
            }
        }
        if unread.is_empty() && named.is_empty() {
            return Ok((
                parsed,
                Self {
                    files,
                    names: FxHashMap::default(),
                },
            ));
        }
        let vfs = &*core.services().vfs;
        let looked = try_join(read(core, unread), look_up(vfs, named.into_iter().collect()));
        let (read, names) = reading(core, looked)
            .await?
            .map_err(|err| CmdError::user(format!("Cannot read the files to edit: {err}")))?;
        files.extend(read.into_iter().map(|(path, result)| {
            let visitor = match open.remove(&path) {
                Some(Open::Visited(buffer, binding)) => Some((buffer, binding)),
                _ => None,
            };
            let found = result.map(|file| Found::Disk {
                hash: file.map(|file| file.hash),
                visitor,
            });
            (path, found)
        }));
        Ok((parsed, Self { files, names }))
    }

    pub(super) fn names(&mut self, steps: &[Step]) -> Result<Names, StepError> {
        if !steps.iter().any(Step::is_operation) {
            return Ok(Names::default());
        }
        let mut names = Names::default();
        let before = plan::names_before(steps);
        let spelled = steps
            .iter()
            .enumerate()
            .flat_map(|(i, step)| step.paths().map(move |path| (i, path)));
        for (i, path) in spelled.chain(before.iter().map(|(path, &i)| (i, path.as_path()))) {
            if names.contains_key(path) {
                continue;
            }
            let name = self
                .names
                .remove(path)
                .unwrap_or_else(|| Err(target_changed(path)));
            names.insert(path.to_path_buf(), name.map_err(|err| (i, err))?);
        }
        Ok(names)
    }

    pub(super) fn select(
        &mut self,
        steps: &[Planned],
        files: Vec<EditedFile>,
        operations: &[Operation],
        rename_started: Option<SystemTime>,
    ) -> Result<(Vec<Edited>, Checks), StepError> {
        let mut checks = Checks::default();
        for (i, planned) in steps.iter().enumerate().filter(|(_, step)| step.skipped) {
            // An operation skipped because of what was there must still be a no-op.
            let (path, present) = match &planned.step {
                Step::Rename { to, .. } | Step::Create { path: to, .. } => (to, true),
                Step::Delete { path, .. } => (path, false),
                _ => continue,
            };
            checks.skipped.push((i, path.clone(), present));
        }
        let mut edited = Vec::with_capacity(files.len());
        for EditedFile { path, edits } in files {
            let first = edits[0];
            if let Some(&i) = edits.iter().find(|&&i| steps[i].step.path() != path.as_path()) {
                checks.moved.push((i, path.clone()));
            }
            let source = self.source(steps, &path, first, &edits)?;
            checks.files.insert(path.clone(), (first, source.clone()));
            edited.push(Edited { path, edits, source });
        }
        for Operation { step, kind } in operations {
            let Some((name, stat)) = kind.takes_away() else {
                continue;
            };
            if stat.kind == FileKind::File && !checks.files.contains_key(&name.path) {
                let source = self.source(steps, &name.path, *step, &[])?;
                checks.files.insert(name.path.clone(), (*step, source));
            }
            if matches!(kind, Kind::Delete { .. }) {
                let hash = checks
                    .files
                    .get(&name.path)
                    .and_then(|(_, source)| source.disk_hash())
                    .ok_or_else(|| (*step, target_changed(&name.path)))?;
                checks.deletions.insert(name.path.clone(), hash);
            }
            if let Some(started) = rename_started {
                let source = checks.files.get(&name.path).map(|(_, source)| source);
                check_rename_source(&name.path, stat, source, started).map_err(|err| (*step, err))?;
            }
        }
        Ok((edited, checks))
    }

    fn source(
        &mut self,
        steps: &[Planned],
        path: &Path,
        first: usize,
        edits: &[usize],
    ) -> Result<Source, StepError> {
        let found = self
            .files
            .remove(path)
            .unwrap_or_else(|| Err(target_changed(path)));
        let found = found.map_err(|err| (first, err))?;
        let mut versions = edits.iter().filter_map(|&i| match &steps[i].step {
            Step::Edit { version, .. } => Some((i, (*version)?)),
            _ => None,
        });
        let another_version = |i| (i, plan::another_version(path));
        let source = match found {
            Found::Document(document) => {
                let mut named: Option<&Synced> = None;
                for (i, version) in versions {
                    // A save with text may have made the number ambiguous since the request.
                    let mut sent = document.sent.iter().chain([&document.base]);
                    let text = sent.find(|text| text.sent == version);
                    let text = text.filter(|s| {
                        s.revision == attach::Revision::Numbered
                            && named.is_none_or(|named| named.sent == version)
                    });
                    named = Some(text.ok_or_else(|| another_version(i))?);
                }
                Source::Document {
                    buffer: document.buffer,
                    attachment: document.attachment,
                    binding: Arc::clone(&document.binding),
                    base: named.unwrap_or(&document.base).clone(),
                    disk_hash: document.disk_hash,
                }
            }
            Found::Disk { hash, visitor } => {
                if let Some((i, _)) = versions.find(|(_, v)| plan::names_a_text(*v)) {
                    return Err(another_version(i));
                }
                Source::Disk { hash, visitor }
            }
        };
        Ok(source)
    }
}

impl Source {
    fn disk_hash(&self) -> Option<u128> {
        match self {
            Self::Document { disk_hash, .. } => *disk_hash,
            Self::Disk { hash, .. } => *hash,
        }
    }
}

/// The reply's snapshot alone cannot authorize removing a file replaced during the request.
fn check_rename_source(path: &Path, stat: &Stat, source: Option<&Source>, started: SystemTime) -> CmdResult {
    if let Some(Source::Document { binding, .. }) = source {
        if !binding.stat.as_ref().is_some_and(|old| stat.is_unchanged(old)) {
            return Err(target_changed(path));
        }
        return Ok(());
    }
    // A remote timestamp cannot be compared with the client's clock.
    if !ssh::is_remote(path)
        && stat.tells_apart()
        && let Some(modified) = stat.mtime
    {
        if modified >= started || stat.entry_time.is_some_and(|time| time >= started) {
            return Err(target_changed(path));
        }
        // A whole-second mtime may include writes later in that same second.
        if stat.has_exact_time()
            || started
                .duration_since(modified)
                .is_ok_and(|age| age.as_secs() > 0)
        {
            return Ok(());
        }
    }
    Err(CmdError::user(format!(
        "Cannot verify that {} predates the rename request",
        path.display()
    )))
}

#[derive(Default)]
pub(super) struct Checks {
    files: FxHashMap<PathBuf, (usize, Source)>,
    deletions: FxHashMap<PathBuf, u128>,
    /// The old names of text edits that refer to a file by its new name.
    moved: Vec<(usize, PathBuf)>,
    /// The presence or absence that allowed a step to be skipped.
    skipped: Vec<(usize, PathBuf, bool)>,
}

impl Checks {
    /// Later edits to newly created files have their own guards. Keep only what
    /// must be verified again after waiting for other operations and saves.
    pub(super) fn keep_deletions(&mut self) {
        self.files.clear();
        self.moved.clear();
        self.skipped.clear();
    }

    /// A preceding operation on a hard link can change ctime. Pass the stamp from the
    /// last verified read to the unlink, still requiring the original file and bytes.
    pub(super) async fn deletion(&self, core: &AsyncCx, path: &Path, known: &Stat) -> Result<Stat, CmdError> {
        let expected = self.deletions.get(path).ok_or_else(|| target_changed(path))?;
        let mut found = read(core, vec![path.to_path_buf()])
            .await
            .map_err(|err| unchecked(path, &err))?;
        let (_, now) = found.pop().ok_or_else(|| target_changed(path))?;
        let file = now?.ok_or_else(|| target_changed(path))?;
        if file.hash != *expected || !file.stat.is_unchanged(known) {
            return Err(target_changed(path));
        }
        // A batch lookup may lack the ID supplied by the original entry lookup.
        Ok(Stat {
            id: file.stat.id.or(known.id),
            entry_time: file.stat.entry_time.or(known.entry_time),
            ..file.stat
        })
    }

    pub(super) fn buffers(&self, ed: &Editor) -> Result<(), StepError> {
        for (path, (step, source)) in &self.files {
            if !source.is_there(ed) {
                return Err((*step, target_changed(path)));
            }
        }
        Ok(())
    }

    /// A visit can return a cached buffer, even with a disk change still waiting for the watcher.
    /// Check the bytes at the original name as well as the buffer that will receive the edit.
    pub(super) async fn disk(&self, core: &AsyncCx, operations: &[Operation]) -> Result<(), StepError> {
        let paths: Vec<_> = self
            .files
            .iter()
            .filter(|(path, (_, source))| {
                matches!(source, Source::Disk { .. }) || self.deletions.contains_key(*path)
            })
            .map(|(path, _)| path.clone())
            .collect();
        if let Some(first) = paths.first() {
            let step = self.files[first].0;
            let first = first.clone();
            let read = read(core, paths)
                .await
                .map_err(|err| (step, unchecked(&first, &err)))?;
            for (path, now) in read {
                let (step, source) = &self.files[&path];
                let now = now.map_err(|err| (*step, err))?;
                if source.disk_hash() != now.map(|file| file.hash) {
                    return Err((*step, target_changed(&path)));
                }
            }
        }
        self.entries(&*core.services().vfs, operations).await
    }

    async fn entries(&self, vfs: &dyn Vfs, operations: &[Operation]) -> Result<(), StepError> {
        let paths: Vec<PathBuf> = operations
            .iter()
            .flat_map(|operation| match &operation.kind {
                Kind::Create { path, .. } | Kind::Directory { path } => vec![path.clone()],
                Kind::Rename { from, to, .. } => vec![from.path.clone(), to.path.clone()],
                Kind::Delete { name, .. } => vec![name.path.clone()],
            })
            .chain(self.moved.iter().map(|(_, path)| path.clone()))
            .chain(self.skipped.iter().map(|(_, path, _)| path.clone()))
            .collect();
        let Some(first) = paths.first() else {
            return Ok(());
        };
        let entries = Entries::of(vfs, &paths).await;
        let entries =
            entries.map_err(|err| (operations.first().map_or(0, |op| op.step), unchecked(first, &err)))?;
        for Operation { step, kind } in operations {
            still(&entries, kind).map_err(|err| (*step, err))?;
        }
        for (step, path) in &self.moved {
            if entries
                .link(path)
                .map_err(|err| (*step, unchecked(path, &err)))?
                .is_some()
            {
                return Err((*step, target_changed(path)));
            }
        }
        for (step, path, present) in &self.skipped {
            let now = entries.get(path).map_err(|err| (*step, unchecked(path, &err)))?;
            if now.is_some() != *present {
                return Err((*step, target_changed(path)));
            }
        }
        Ok(())
    }
}

struct ReadFile {
    stat: Stat,
    hash: u128,
}

/// Reject files whose metadata changed during the read.
async fn read(
    core: &AsyncCx,
    paths: Vec<PathBuf>,
) -> io::Result<Vec<(PathBuf, Result<Option<ReadFile>, CmdError>)>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let vfs = &core.services().vfs;
    let before = vfs.stat_many_checked(paths.clone()).await?;
    let hashes = stream::iter(paths.iter().zip(&before)).map(|(path, stat)| async move {
        match stat {
            // The read of a pipe or a device may never end.
            Ok(stat) if stat.kind != FileKind::File => Some(Err(io::Error::other("not a regular file"))),
            Ok(_) => Some(sync::fingerprint_of(core, path).await),
            Err(_) => None,
        }
    });
    let hashes: Vec<_> = hashes.buffered(AT_ONCE).collect().await;
    let after = vfs.stat_many_checked(paths.clone()).await?;
    if before.len() != paths.len() || after.len() != paths.len() {
        return Err(io::Error::other("incomplete file metadata"));
    }
    let looks = before.into_iter().zip(after).zip(hashes);
    Ok(paths
        .into_iter()
        .zip(looks)
        .map(|(path, ((before, after), hash))| {
            let read = match (if_present(before), if_present(after), hash) {
                (Err(err), _, _) | (_, Err(err), _) => Err(unchecked(&path, &err)),
                (Ok(None), Ok(None), None) => Ok(None),
                (Ok(Some(before)), Ok(Some(stat)), Some(hash))
                    if before == stat && before.entry_time == stat.entry_time =>
                {
                    hash.map(|hash| Some(ReadFile { stat, hash }))
                        .map_err(|err| unchecked(&path, &err))
                }
                _ => Err(target_changed(&path)),
            };
            (path, read)
        })
        .collect())
}

/// A dangling symlink still occupies its name, so inspect entries without following links.
struct Entries(FxHashMap<PathBuf, io::Result<Option<Stat>>>);

fn above(path: &Path) -> impl Iterator<Item = PathBuf> {
    std::iter::successors(ssh::parent(path), |dir| ssh::parent(dir))
}

impl Entries {
    async fn of(vfs: &dyn Vfs, paths: &[PathBuf]) -> io::Result<Self> {
        let mut all: FxHashSet<PathBuf> = paths.iter().cloned().collect();
        for path in paths {
            for dir in above(path) {
                // If we've seen this directory, its ancestors are covered too.
                if !all.insert(dir) {
                    break;
                }
            }
        }
        let all: Vec<PathBuf> = all.into_iter().collect();
        let stats = vfs.lstat_many_checked(all.clone()).await?;
        if stats.len() != all.len() {
            return Err(io::Error::other("incomplete file metadata"));
        }
        let entries = all.into_iter().zip(stats).map(|(path, stat)| {
            let stat = match if_present(stat) {
                // The offending ancestor has its own entry.
                Err(err) if err.kind() == io::ErrorKind::NotADirectory => Ok(None),
                stat => stat,
            };
            (path, stat)
        });
        Ok(Self(entries.collect()))
    }

    fn get(&self, path: &Path) -> io::Result<Option<&Stat>> {
        match self.0.get(path) {
            Some(Ok(stat)) => Ok(stat.as_ref()),
            Some(Err(err)) => Err(io::Error::new(err.kind(), err.to_string())),
            None => Ok(None),
        }
    }

    fn link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        for part in std::iter::once(path.to_path_buf()).chain(above(path)) {
            if self.get(&part)?.is_some_and(Stat::is_link) {
                return Ok(Some(part));
            }
        }
        Ok(None)
    }

    fn directory(&self, path: &Path) -> io::Result<Option<(PathBuf, &Stat)>> {
        for dir in above(path) {
            if let Some(stat) = self.get(&dir)? {
                return match stat.kind {
                    FileKind::Dir | FileKind::Symlink => Ok(Some((dir, stat))),
                    _ => Err(io::ErrorKind::NotADirectory.into()),
                };
            }
        }
        Ok(None)
    }
}

fn is_direct(path: &Path) -> bool {
    path.file_name().is_some() && !path.components().any(|part| part == Component::ParentDir)
}

async fn look_up(
    vfs: &dyn Vfs,
    paths: Vec<PathBuf>,
) -> io::Result<FxHashMap<PathBuf, Result<Name, CmdError>>> {
    let (paths, wrong): (Vec<_>, Vec<_>) = paths.into_iter().partition(|path| is_direct(path));
    let mut names: FxHashMap<PathBuf, Result<Name, CmdError>> = wrong
        .into_iter()
        .map(|path| {
            let why = format!("The server names {}, not its real path", path.display());
            (path, Err(CmdError::user(why)))
        })
        .collect();
    if paths.is_empty() {
        return Ok(names);
    }
    let entries = Entries::of(vfs, &paths).await?;
    let there: FxHashMap<PathBuf, FileKind> = paths
        .iter()
        .filter_map(|path| entries.directory(path).ok()?)
        .map(|(dir, stat)| (dir, stat.kind))
        .collect();
    let real: FxHashMap<PathBuf, io::Result<PathBuf>> = stream::iter(there)
        .map(|(dir, kind)| async move { (dir.clone(), real_directory(vfs, &dir, kind).await) })
        .buffer_unordered(AT_ONCE)
        .collect()
        .await;
    let (entries, real) = (&entries, &real);
    let looked = stream::iter(paths).map(|path| async move {
        let name = name(vfs, entries, real, &path).await;
        let name = name.map_err(|err| unchecked(&path, &err));
        (path, name)
    });
    names.extend(looked.buffer_unordered(AT_ONCE).collect::<Vec<_>>().await);
    Ok(names)
}

async fn real_directory(vfs: &dyn Vfs, dir: &Path, kind: FileKind) -> io::Result<PathBuf> {
    let real = match vfs.canonicalize(dir).await {
        Err(err) if err.kind() == io::ErrorKind::Unsupported => return Ok(dir.to_path_buf()),
        // A dangling link cannot serve as a parent directory.
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        real => real?,
    };
    if kind == FileKind::Symlink && vfs.stat(&real).await?.kind != FileKind::Dir {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(real)
}

async fn name(
    vfs: &dyn Vfs,
    entries: &Entries,
    real: &FxHashMap<PathBuf, io::Result<PathBuf>>,
    path: &Path,
) -> io::Result<Name> {
    let stat = entries.get(path)?.cloned();
    let directory = entries.directory(path)?;
    let real = match &directory {
        // The directory's own name can differ in spelling from the server's, too.
        _ if stat.as_ref().is_some_and(|stat| stat.kind == FileKind::Dir) => {
            real_directory(vfs, path, FileKind::Dir).await?
        }
        Some((dir, _)) => {
            let missing = path.strip_prefix(dir).unwrap_or(Path::new(""));
            match real.get(dir) {
                Some(Ok(real)) => plan::below(real, missing),
                Some(Err(err)) => return Err(io::Error::new(err.kind(), err.to_string())),
                None => path.to_path_buf(),
            }
        }
        None => path.to_path_buf(),
    };
    let target = if stat.as_ref().is_some_and(|stat| stat.kind == FileKind::Symlink) {
        if_present(vfs.canonicalize(path).await)?
    } else {
        None
    };
    Ok(Name {
        path: path.to_path_buf(),
        file: target.unwrap_or_else(|| real.clone()),
        real,
        stat,
        link: entries.link(path)?,
        device: directory.and_then(|(_, stat)| Some(stat.id?.dev)),
    })
}

fn still(entries: &Entries, kind: &Kind) -> CmdResult {
    let look = |path: &Path| {
        if entries.link(path).map_err(|err| unchecked(path, &err))?.is_some() {
            return Err(target_changed(path));
        }
        entries.directory(path).map_err(|err| unchecked(path, &err))?;
        entries.get(path).map_err(|err| unchecked(path, &err))
    };
    let free = |path: &Path| match look(path)? {
        Some(_) => Err(CmdError::user(format!("{} exists by now", path.display()))),
        None => Ok(()),
    };
    match kind {
        Kind::Directory { path } => match look(path)? {
            Some(stat) if stat.kind != FileKind::Dir => Err(target_changed(path)),
            _ => Ok(()),
        },
        Kind::Create { path, .. } => free(path),
        Kind::Rename { from, to, known } => {
            if !look(&from.path)?.is_some_and(|now| now.moves_as(known)) {
                return Err(target_changed(&from.path));
            }
            free(&to.path)
        }
        Kind::Delete { name, known } => {
            let path = &name.path;
            if look(path)?.is_some_and(|now| now.is_unchanged(known)) {
                return Ok(());
            }
            Err(target_changed(path))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_operation_needs_evidence_that_its_source_predates_the_request() {
        use std::time::Duration;

        let path = Path::new("/w/a.rs");
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(60);
        let mut stat = Stat {
            kind: FileKind::File,
            id: Some(ned_platform::fs::FileId { dev: 1, ino: 2 }),
            mtime: Some(time),
            ..Stat::default()
        };
        assert!(check_rename_source(path, &stat, None, time + Duration::from_millis(500)).is_err());
        let later = time + Duration::from_secs(5);
        assert!(check_rename_source(path, &stat, None, later).is_ok());
        assert!(check_rename_source(Path::new("/ssh:h:/w/a.rs"), &stat, None, later).is_err());
        stat.entry_time = Some(later);
        assert!(check_rename_source(path, &stat, None, later).is_err());
    }

    #[test]
    fn a_path_through_a_parent_is_not_a_name() {
        assert!(!is_direct(Path::new("/w/../a.rs")) && !is_direct(Path::new("/w/..")));
        assert!(is_direct(Path::new("/w/..a.rs")) && is_direct(Path::new("/w/.hidden/a.rs")));
    }
}
