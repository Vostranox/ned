// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Read directory and file listings through the VFS. Sort and format on the CPU pool.
//! Marks and operations rely on unique keys even when names display identically.

pub(crate) mod owners;

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ned_base::{CancelToken, CpuPool, Prio};
use ned_complete::source::Candidate;
use ned_core::list::{FileRef, Target};
use ned_core::registry::{RegisterError, Registrar};
use ned_platform::fs::{DirEntry, FileId, FileKind, FileType, REPLACED, Special, Stat, Vfs};
use rustc_hash::{FxHashMap, FxHashSet};

use self::owners::{HostIds, HostOwners, Owners};
use crate::listing_format::{self, Line, LsEntry, Now, Stamp, Widths};
use crate::natural_sort;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Sort {
    #[default]
    Name,
    /// By modification time, newest first, directories mixed with the files.
    Date,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Use `sub/name` for subtree entries and the listed path for file lists.
    pub key: Arc<str>,
    /// Its absolute path.
    pub path: PathBuf,
    /// The entry's own id, even for a symlink.
    pub id: Option<FileId>,
    /// Its creation or status change time, where the listing supplies one.
    pub entry_time: Option<SystemTime>,
    pub ls: LsEntry,
    /// Includes links to directories.
    pub is_dir: bool,
    pub broken: bool,
    pub depth: u16,
}

impl Entry {
    /// Marks and file operations must skip these two entries.
    pub fn is_dots(&self) -> bool {
        self.depth == 0 && matches!(&*self.key, "." | "..")
    }

    pub fn is_link(&self) -> bool {
        self.ls.kind == FileType::Symlink
    }

    /// A new entry can reuse both the name and the inode of a deleted one.
    pub(crate) fn same_identity(&self, id: Option<FileId>, entry_time: Option<SystemTime>) -> bool {
        self.id.zip(id).is_none_or(|(a, b)| a == b)
            && self.entry_time.zip(entry_time).is_none_or(|(a, b)| a == b)
    }

    pub(crate) fn same_entry(&self, other: &Self) -> bool {
        self.same_identity(other.id, other.entry_time)
            && self.ls.kind == other.ls.kind
            && self.ls.link == other.ls.link
    }

    /// Check the listed entry just before changing it. A directory's contents may have
    /// changed as its children were renamed. A link must still have its old target.
    pub(crate) async fn check_at(&self, vfs: &dyn Vfs, path: &Path) -> io::Result<()> {
        self.check(path, vfs.lstat_many(vec![path.to_owned()]).await.pop().flatten())
    }

    /// A write need not replace the entry. Do not delete newer contents on
    /// the strength of a confirmation for an older listing.
    pub(crate) async fn check_contents(
        &self,
        vfs: &dyn Vfs,
        changed: Option<SystemTime>,
    ) -> io::Result<Stat> {
        let stat = vfs.lstat(&self.path).await?;
        if self.ls.kind != stat.file_type()
            || changed.is_some_and(|time| stat.entry_time != Some(time))
            || self.ls.mtime != stamp(stat.mtime)
            || (stat.kind == FileKind::File && self.ls.size != stat.len)
        {
            return Err(io::Error::other(REPLACED));
        }
        Ok(stat)
    }

    /// One lookup per batch, including on a remote host.
    pub(crate) async fn check_all(vfs: &dyn Vfs, files: &[Arc<Entry>]) -> io::Result<()> {
        let found = vfs
            .lstat_many(files.iter().map(|f| f.path.clone()).collect())
            .await;
        let mut found = found.into_iter();
        files
            .iter()
            .try_for_each(|f| f.check(&f.path, found.next().flatten()))
    }

    pub(crate) fn check(&self, path: &Path, now: Option<DirEntry>) -> io::Result<()> {
        let now = now.ok_or_else(|| io::Error::other(REPLACED))?;
        // Our own rename can change the fallback status time, even for a temporary name.
        let time = if path == self.path {
            now.stat.entry_time
        } else {
            None
        };
        if self.same_identity(now.stat.id, time)
            && (self.id.zip(now.stat.id).is_some()
                || now.stat.kind != FileKind::File
                || self.ls.size == now.stat.len && self.ls.mtime == stamp(now.stat.mtime))
            && self.ls.kind == now.stat.file_type()
            && (!self.is_link()
                || now
                    .link_target
                    .as_deref()
                    .map(ned_platform::path::shown)
                    .as_deref()
                    == self.ls.link.as_deref())
        {
            Ok(())
        } else {
            Err(io::Error::other(REPLACED))
        }
    }

    pub(crate) fn relative_to(&self, root: &Path) -> String {
        self.path
            .strip_prefix(root)
            .unwrap_or(&self.path)
            .to_string_lossy()
            .into_owned()
    }
}

#[derive(Clone, Debug, Default)]
pub struct Listed {
    pub entries: Vec<(Arc<Entry>, Line)>,
    index: FxHashMap<Arc<str>, usize>,
}

impl Listed {
    pub fn new(entries: Vec<Entry>, sort: Sort, now: Now<'_>) -> Listed {
        Listed::formatted(entries.into_iter().map(Arc::new).collect(), sort, now)
    }

    fn formatted(mut entries: Vec<Arc<Entry>>, sort: Sort, now: Now<'_>) -> Listed {
        sort_by(&mut entries, |e| e, sort);
        let widths = Widths::of(entries.iter().map(|e| &e.ls), now);
        let entries = entries
            .into_iter()
            .map(|e| {
                let line = listing_format::format_line(&e.ls, &widths, now);
                (e, line)
            })
            .collect();
        Listed::of(entries)
    }

    fn of(entries: Vec<(Arc<Entry>, Line)>) -> Listed {
        let index = entries
            .iter()
            .enumerate()
            .map(|(i, (e, _))| (Arc::clone(&e.key), i))
            .collect();
        Listed { entries, index }
    }

    /// Column widths are independent of order.
    pub fn resorted(&self, sort: Sort) -> Listed {
        let mut entries = self.entries.clone();
        sort_by(&mut entries, |(e, _)| e, sort);
        Listed::of(entries)
    }

    pub fn get(&self, key: &str) -> Option<&Arc<Entry>> {
        self.index.get(key).map(|&i| &self.entries[i].0)
    }

    fn holds_any(&self, fresh: &FxHashMap<Arc<str>, Entry>) -> bool {
        fresh.keys().any(|key| self.index.contains_key(key))
    }

    /// Reformat the whole listing because one change can affect a column's width.
    fn renewed(&self, fresh: &mut FxHashMap<Arc<str>, Entry>, sort: Sort, now: Now<'_>) -> Listed {
        let entries = self
            .entries
            .iter()
            .map(|(e, _)| fresh.remove(&e.key).map_or_else(|| Arc::clone(e), Arc::new))
            .collect();
        Listed::formatted(entries, sort, now)
    }
}

/// Share unchanged listings when expanding or folding a subtree.
#[derive(Clone, Debug, Default)]
pub struct Tree {
    pub root: Arc<Listed>,
    pub subtrees: FxHashMap<Arc<str>, Arc<Listed>>,
    /// The directories of a file list's files, sorted (none for a directory's listing).
    pub dirs: Arc<[PathBuf]>,
}

impl Tree {
    /// Every entry in display order, subtrees after their directory, with its line.
    pub fn walk(&self) -> Vec<(&Arc<Entry>, &Line)> {
        let mut out = Vec::with_capacity(self.len());
        self.walk_into(&self.root, &mut out);
        out
    }

    fn walk_into<'a>(&'a self, listed: &'a Listed, out: &mut Vec<(&'a Arc<Entry>, &'a Line)>) {
        for (entry, line) in &listed.entries {
            out.push((entry, line));
            if let Some(sub) = self.subtrees.get(&entry.key) {
                self.walk_into(sub, out);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.root.entries.len() + self.subtrees.values().map(|l| l.entries.len()).sum::<usize>()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn lists_files_in(&self, dir: &Path) -> bool {
        self.dirs.binary_search_by(|d| d.as_path().cmp(dir)).is_ok()
    }

    pub fn get(&self, key: &str) -> Option<&Arc<Entry>> {
        key.rsplit_once('/')
            .and_then(|(parent, _)| self.subtrees.get(parent)?.get(key))
            .or_else(|| self.root.get(key))
    }

    pub fn keeping(&self, keep: impl Fn(&str) -> bool) -> Tree {
        Tree {
            root: Arc::clone(&self.root),
            subtrees: self
                .subtrees
                .iter()
                .filter(|(key, _)| keep(key))
                .map(|(key, listed)| (Arc::clone(key), Arc::clone(listed)))
                .collect(),
            dirs: Arc::clone(&self.dirs),
        }
    }

    pub fn with(&self, added: Vec<(Arc<str>, Listed)>) -> Tree {
        let mut tree = self.keeping(|_| true);
        for (key, listed) in added {
            tree.subtrees.insert(key, Arc::new(listed));
        }
        tree
    }

    pub fn renewed(&self, fresh: Vec<Entry>, sort: Sort, now: Now<'_>) -> Tree {
        let mut fresh: FxHashMap<Arc<str>, Entry> =
            fresh.into_iter().map(|e| (Arc::clone(&e.key), e)).collect();
        let mut renew = |listed: &Arc<Listed>| {
            if listed.holds_any(&fresh) {
                Arc::new(listed.renewed(&mut fresh, sort, now))
            } else {
                Arc::clone(listed)
            }
        };
        Tree {
            root: renew(&self.root),
            subtrees: self
                .subtrees
                .iter()
                .map(|(key, listed)| (Arc::clone(key), renew(listed)))
                .collect(),
            dirs: Arc::clone(&self.dirs),
        }
    }

    pub fn resorted(&self, sort: Sort) -> Tree {
        Tree {
            root: Arc::new(self.root.resorted(sort)),
            subtrees: self
                .subtrees
                .iter()
                .map(|(key, listed)| (Arc::clone(key), Arc::new(listed.resorted(sort))))
                .collect(),
            dirs: Arc::clone(&self.dirs),
        }
    }
}

fn sort_by<T>(items: &mut [T], entry: impl Fn(&T) -> &Entry, sort: Sort) {
    items.sort_by(|a, b| {
        let (a, b) = (entry(a), entry(b));
        match sort {
            Sort::Name => b
                .is_dir
                .cmp(&a.is_dir)
                .then_with(|| natural_sort::compare(&a.ls.name, &b.ls.name)),
            Sort::Date => {
                b.ls.mtime
                    .cmp(&a.ls.mtime)
                    .then_with(|| a.ls.name.as_bytes().cmp(b.ls.name.as_bytes()))
            }
        }
    });
}

pub fn sort_entries(entries: &mut [Entry], sort: Sort) {
    sort_by(entries, |e| e, sort);
}

pub fn now() -> Stamp {
    stamp(Some(SystemTime::now())).unwrap_or_default()
}

fn stamp(t: Option<SystemTime>) -> Option<Stamp> {
    let since = t?.duration_since(UNIX_EPOCH).ok()?;
    Some(Stamp {
        secs: i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
        nanos: since.subsec_nanos(),
    })
}

pub fn shown(name: &OsStr) -> String {
    name.to_string_lossy().into_owned()
}

/// The key of a file name: its text, every byte that is no UTF-8 written `\xHH` and every backslash
/// doubled, so that two names never share a key (the lossy text gives `caf\xE9` and `caf\xE8` one).
pub fn key_of(name: &OsStr) -> Cow<'_, str> {
    key_of_bytes(name.as_encoded_bytes())
}

fn key_of_bytes(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(bytes)
        && !text.contains('\\')
    {
        return Cow::Borrowed(text);
    }
    let mut key = String::with_capacity(bytes.len() + 8);
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            if c == '\\' {
                key.push('\\');
            }
            key.push(c);
        }
        for byte in chunk.invalid() {
            let _ = write!(key, "\\x{byte:02X}");
        }
    }
    Cow::Owned(key)
}

pub fn key_of_rel(rel: &Path) -> String {
    let mut key = String::new();
    for component in rel.components() {
        if let Component::Normal(name) = component {
            if !key.is_empty() {
                key.push('/');
            }
            key.push_str(&key_of(name));
        }
    }
    key
}

/// Run on the CPU pool because exports include every matching candidate.
pub fn candidate_paths(candidates: &[Candidate], dir: &Path) -> Vec<PathBuf> {
    candidates
        .iter()
        .map(|c| {
            let named = match &c.target {
                Some(Target::Location {
                    file: FileRef::Path(p),
                    ..
                })
                | Some(Target::Dir(p)) => p.as_path(),
                _ => Path::new(&*c.text),
            };
            listed_path(named, dir)
        })
        .collect()
}

pub(crate) fn listed_path(named: &Path, dir: &Path) -> PathBuf {
    let path = ned_core::project::root::normalize(&dir.join(named));
    match path.strip_prefix(dir) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel.to_owned(),
        _ => path,
    }
}

#[derive(Clone)]
pub struct Reader {
    pub vfs: Arc<dyn Vfs>,
    pub cpu: CpuPool,
}

pub struct RawDir {
    dir: PathBuf,
    prefix: String,
    depth: u16,
    listed: Vec<DirEntry>,
    /// The symbolic links' indices in `listed`, ascending.
    links: Vec<usize>,
    /// The metadata of each link's target (`None` when broken), in the order of `links`.
    targets: Vec<Option<Stat>>,
    dots: Option<(Stat, Stat)>,
}

impl RawDir {
    pub(crate) fn ids(&self, ids: &mut HostIds) {
        let ids = ids.at(&self.dir);
        let dots = self.dots.iter().flat_map(|(here, up)| [here, up]);
        for stat in self.listed.iter().map(|e| &e.stat).chain(dots) {
            ids.add(stat);
        }
    }

    pub(crate) fn into_entries(self, owners: &HostOwners) -> Vec<Entry> {
        let owners = owners.at(&self.dir);
        let RawDir {
            dir,
            prefix,
            depth,
            listed,
            links,
            targets,
            dots,
        } = self;
        let mut targets = links.into_iter().zip(targets).peekable();
        let mut entries: Vec<Entry> = listed
            .into_iter()
            .enumerate()
            .map(|(i, e)| {
                let target = targets.next_if(|(at, _)| *at == i).map(|(_, t)| t);
                let key = format!("{prefix}{}", key_of(&e.name));
                let found = Found {
                    name: shown(&e.name),
                    stat: e.stat,
                    link: e.link_target,
                    target,
                };
                entry(key, dir.join(&e.name), found, depth, owners)
            })
            .collect();
        if let Some((here, parent)) = dots {
            let up = ned_platform::fs::ssh::parent(&dir).unwrap_or_else(|| dir.clone());
            entries.push(entry(
                ".".to_owned(),
                dir.clone(),
                Found::dots(".", here),
                depth,
                owners,
            ));
            entries.push(entry(
                "..".to_owned(),
                up,
                Found::dots("..", parent),
                depth,
                owners,
            ));
        }
        entries
    }
}

pub struct RawEntries {
    old: Vec<Arc<Entry>>,
    /// Must stay in `old` order so each result keeps the right key and path.
    found: Vec<DirEntry>,
    /// What the links among them point at (`None` when broken), in their order.
    targets: Vec<Option<Stat>>,
}

impl RawEntries {
    pub(crate) fn ids(&self, ids: &mut HostIds) {
        for (old, found) in self.old.iter().zip(&self.found) {
            ids.at(&old.path).add(&found.stat);
        }
    }

    pub(crate) fn into_entries(self, owners: &HostOwners) -> Vec<Entry> {
        let mut targets = self.targets.into_iter();
        self.old
            .iter()
            .zip(self.found)
            .map(|(old, e)| {
                let target = (e.stat.kind == FileKind::Symlink).then(|| targets.next().flatten());
                let found = Found {
                    name: shown(&e.name),
                    stat: e.stat,
                    link: e.link_target,
                    target,
                };
                entry(
                    old.key.to_string(),
                    old.path.clone(),
                    found,
                    old.depth,
                    owners.at(&old.path),
                )
            })
            .collect()
    }
}

#[derive(Default)]
pub struct RawFiles {
    /// The first path supplies the display name and key. Operations use the second.
    found: Vec<(PathBuf, PathBuf, Probe)>,
    dirs: Vec<PathBuf>,
    kept: Vec<Entry>,
    pub(crate) error: Option<String>,
}

struct Probe {
    entry: DirEntry,
    /// For a symbolic link, the metadata of what it points at (`None` when broken).
    target: Option<Option<Stat>>,
}

fn file_key(rel: &Path) -> String {
    if rel.has_root() {
        key_of(rel.as_os_str()).into_owned()
    } else {
        key_of_rel(rel)
    }
}

impl RawFiles {
    pub(crate) fn ids(&self, ids: &mut HostIds) {
        for (_, path, probe) in &self.found {
            ids.at(path).add(&probe.entry.stat);
        }
    }

    pub(crate) fn into_entries(self, owners: &HostOwners) -> Vec<Entry> {
        self.found
            .into_iter()
            .map(|(rel, path, probe)| {
                let found = Found {
                    name: ned_platform::path::shown(&rel).into_owned(),
                    stat: probe.entry.stat,
                    link: probe.entry.link_target,
                    target: probe.target,
                };
                let owners = owners.at(&path);
                entry(file_key(&rel), path, found, 0, owners)
            })
            .chain(self.kept)
            .collect()
    }

    pub(crate) fn take_dirs(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.dirs)
    }
}

impl Reader {
    pub async fn read_dir(&self, dir: &Path, prefix: &str, depth: u16, dots: bool) -> io::Result<RawDir> {
        // Issue both stats together so they share a remote call.
        let parent = dir.join("..");
        let (listed, dots) = futures_util::join!(self.vfs.list_dir(dir), async {
            if !dots {
                return Ok(None);
            }
            // Let the kernel resolve `..` so a directory reached through a link has its physical parent.
            let (own, up) = futures_util::join!(self.vfs.stat(dir), self.vfs.stat(&parent));
            Ok::<_, io::Error>(Some((own?, up?)))
        });
        let (listed, links, targets) = self.link_targets(dir, listed?).await?;
        let dots = dots?;
        Ok(RawDir {
            dir: dir.to_path_buf(),
            prefix: prefix.to_owned(),
            depth,
            listed,
            links,
            targets,
            dots,
        })
    }

    /// Omit duplicates and missing files. A dropped pool job interrupts the read.
    pub async fn read_files(
        &self,
        root: &Path,
        paths: Arc<Vec<PathBuf>>,
        previous: Option<Arc<Tree>>,
    ) -> io::Result<RawFiles> {
        let root = root.to_path_buf();
        let (rels, full) = self
            .on_pool(move || {
                let mut seen = FxHashSet::default();
                let rels: Vec<PathBuf> = paths
                    .iter()
                    .filter(|rel| seen.insert(rel.as_path()))
                    .cloned()
                    .collect();
                let full: Vec<PathBuf> = rels.iter().map(|rel| root.join(rel)).collect();
                (rels, full)
            })
            .await?;
        let mut entries = self.vfs.lstat_many(full.clone()).await;
        let (mut entries, mut links, missing) = self
            .on_pool(move || {
                entries.resize_with(full.len(), || None);
                let mut links = Vec::new();
                let mut missing = Vec::new();
                for (i, entry) in entries.iter().enumerate() {
                    match entry {
                        Some(e) if e.stat.kind == FileKind::Symlink => links.push(full[i].clone()),
                        None => missing.push(i),
                        Some(_) => {}
                    }
                }
                ((rels, full, entries), links, missing)
            })
            .await?;
        let mut unavailable = FxHashSet::default();
        let mut error = None;
        if !missing.is_empty() {
            let (_, full, found) = &mut entries;
            let mut failed = |path: &Path, err: io::Error| {
                error.get_or_insert_with(|| format!("{}: {err}", ned_platform::path::shown(path)));
                unavailable.insert(path.to_owned());
            };
            // None also covers failed lookups. Recheck only these paths, keeping good siblings.
            let paths = missing.iter().map(|&i| full[i].clone()).collect();
            let checked = self.vfs.lstat_many_checked(paths).await;
            let mut parents = FxHashSet::default();
            let mut retry = Vec::new();
            for (i, result) in batch_results(missing, checked) {
                let path = &full[i];
                match result {
                    Ok(stat) if stat.kind == FileKind::Symlink => retry.push(i),
                    Ok(stat) => {
                        found[i] = Some(DirEntry {
                            name: path.file_name().unwrap_or_default().to_owned(),
                            stat,
                            link_target: None,
                        });
                    }
                    Err(err) if err.kind() != io::ErrorKind::NotFound => failed(path, err),
                    Err(_) => {
                        if let Some(parent) = path.parent()
                            && previous.as_ref().is_some_and(|tree| tree.lists_files_in(parent))
                        {
                            parents.insert(parent.to_owned());
                        }
                    }
                }
            }
            // A reappearing link still needs its link text and its place in the target batch.
            if !retry.is_empty() {
                let paths = retry.iter().map(|&i| full[i].clone()).collect();
                let mut fresh = self.vfs.lstat_many(paths).await.into_iter();
                for i in retry {
                    found[i] = fresh.next().flatten();
                    if found[i].is_none() {
                        failed(&full[i], io::ErrorKind::Interrupted.into());
                    }
                }
                links = full
                    .iter()
                    .zip(found)
                    .filter_map(|(path, e)| {
                        (e.as_ref()?.stat.kind == FileKind::Symlink).then(|| path.clone())
                    })
                    .collect();
            }
            if !parents.is_empty() {
                let dirs: Vec<_> = parents.into_iter().collect();
                let stats = self.vfs.stat_many_checked(dirs.clone()).await;
                for (dir, stat) in batch_results(&dirs, stats) {
                    if let Err(err) = stat {
                        failed(dir, err);
                    }
                }
            }
        }
        let targets = if links.is_empty() {
            Vec::new()
        } else {
            self.vfs.stat_many(links).await
        };
        self.on_pool(move || {
            let mut raw = found_files(entries, targets, previous.as_deref(), &unavailable);
            raw.error = error;
            raw
        })
        .await
    }

    /// If any entry is gone, return `None` so the caller can relist the directory.
    pub async fn read_entries(&self, old: Vec<Arc<Entry>>) -> Option<RawEntries> {
        let paths = old.iter().map(|e| e.path.clone()).collect();
        let found: Vec<DirEntry> = self
            .vfs
            .lstat_many(paths)
            .await
            .into_iter()
            .collect::<Option<_>>()?;
        let links: Vec<PathBuf> = old
            .iter()
            .zip(&found)
            .filter(|(_, e)| e.stat.kind == FileKind::Symlink)
            .map(|(old, _)| old.path.clone())
            .collect();
        let targets = if links.is_empty() {
            Vec::new()
        } else {
            self.vfs.stat_many(links).await
        };
        Some(RawEntries { old, found, targets })
    }

    async fn link_targets(
        &self,
        dir: &Path,
        listed: Vec<DirEntry>,
    ) -> io::Result<(Vec<DirEntry>, Vec<usize>, Vec<Option<Stat>>)> {
        if !listed.iter().any(|e| e.stat.kind == FileKind::Symlink) {
            return Ok((listed, Vec::new(), Vec::new()));
        }
        let dir = dir.to_path_buf();
        let (listed, links, paths) = self
            .on_pool(move || {
                let (links, paths): (Vec<usize>, Vec<PathBuf>) = listed
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.stat.kind == FileKind::Symlink)
                    .map(|(i, e)| (i, dir.join(&e.name)))
                    .unzip();
                (listed, links, paths)
            })
            .await?;
        let targets = self.vfs.stat_many(paths).await;
        Ok((listed, links, targets))
    }

    async fn on_pool<T: Send + 'static>(&self, f: impl FnOnce() -> T + Send + 'static) -> io::Result<T> {
        pool_read(
            self.cpu
                .run(Prio::Background, CancelToken::detached(), move |_| f())
                .await,
        )
    }
}

/// Only a per-path NotFound confirms absence. A failed or short batch leaves paths unconfirmed.
pub(crate) fn batch_results<T>(
    items: impl IntoIterator<Item = T>,
    batch: io::Result<Vec<io::Result<Stat>>>,
) -> impl Iterator<Item = (T, io::Result<Stat>)> {
    let (results, error) = match batch {
        Ok(results) => (results, io::Error::from(io::ErrorKind::Interrupted)),
        Err(error) => (Vec::new(), error),
    };
    let mut results = results.into_iter();
    items.into_iter().map(move |item| {
        let result = results
            .next()
            .unwrap_or_else(|| Err(io::Error::other(error.to_string())));
        (item, result)
    })
}

fn pool_read<T>(job: Result<T, ned_base::Cancelled>) -> io::Result<T> {
    job.map_err(|_| io::ErrorKind::Interrupted.into())
}

/// `targets` has one result per symlink in entry order.
fn found_files(
    (rels, full, entries): (Vec<PathBuf>, Vec<PathBuf>, Vec<Option<DirEntry>>),
    targets: Vec<Option<Stat>>,
    previous: Option<&Tree>,
    unavailable: &FxHashSet<PathBuf>,
) -> RawFiles {
    let mut targets = targets.into_iter();
    let mut dirs = FxHashSet::default();
    let mut found = Vec::with_capacity(rels.len());
    let mut kept = Vec::new();
    for ((rel, path), entry) in rels.into_iter().zip(full).zip(entries) {
        if entry.is_none() {
            if !unavailable.contains(&path) && !path.parent().is_some_and(|p| unavailable.contains(p)) {
                continue;
            }
            let Some(old) = previous
                .and_then(|tree| tree.root.get(&file_key(&rel)))
                .filter(|old| old.path == path)
            else {
                continue;
            };
            kept.push((**old).clone());
        }
        if let Some(dir) = path.parent()
            && !dirs.contains(dir)
        {
            dirs.insert(dir.to_path_buf());
        }
        if let Some(entry) = entry {
            let target = (entry.stat.kind == FileKind::Symlink).then(|| targets.next().flatten());
            found.push((rel, path, Probe { entry, target }));
        }
    }
    let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
    dirs.sort();
    RawFiles {
        found,
        dirs,
        kept,
        error: None,
    }
}

struct Found {
    name: String,
    stat: Stat,
    link: Option<PathBuf>,
    /// `None` for a non-link, `Some(None)` for a broken link.
    target: Option<Option<Stat>>,
}

impl Found {
    fn dots(name: &str, stat: Stat) -> Found {
        Found {
            name: name.to_owned(),
            stat,
            link: None,
            target: None,
        }
    }
}

fn entry(key: String, path: PathBuf, found: Found, depth: u16, owners: &Owners) -> Entry {
    let Found {
        name,
        stat,
        link,
        target,
    } = found;
    let kind = stat.file_type();
    let is_dir = match &target {
        Some(Some(t)) => t.kind == FileKind::Dir,
        Some(None) => false,
        None => stat.kind == FileKind::Dir,
    };
    Entry {
        key: Arc::from(key),
        path,
        id: stat.id,
        entry_time: stat.entry_time,
        ls: LsEntry {
            name,
            kind,
            mode: stat.mode,
            owner: owners.owner_of(&stat.owner),
            uid: stat.owner.uid(),
            group: owners.group_of(&stat.owner),
            gid: stat.owner.gid(),
            size: stat.len,
            rdev: match stat.special {
                Some(Special::Char { major, minor } | Special::Block { major, minor }) => {
                    Some((major, minor))
                }
                _ => None,
            },
            mtime: stamp(stat.mtime),
            // Strip `\\?\` from junction targets. Windows listings restore native separators.
            link: if kind == FileType::Symlink {
                link.map(|t| ned_platform::path::shown(&t).into_owned())
            } else {
                None
            },
            windows: stat.windows,
        },
        is_dir,
        broken: matches!(target, Some(None)),
        depth,
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reused_inode_can_have_the_same_size_and_modification_time() {
        let at = |nanos| Some(UNIX_EPOCH + std::time::Duration::new(1, nanos));
        let listed = |ino: Option<u64>, entry_time| {
            let found = Found {
                name: "x".into(),
                stat: Stat {
                    id: ino.map(|ino| FileId { dev: 1, ino }),
                    entry_time,
                    mtime: at(300),
                    ..Stat::default()
                },
                link: None,
                target: None,
            };
            entry("x".into(), "x".into(), found, 0, &Owners::default())
        };
        let first = listed(Some(2), at(100));
        let reused = DirEntry {
            name: "x".into(),
            stat: Stat {
                id: first.id,
                entry_time: at(200),
                mtime: at(300),
                ..Stat::default()
            },
            link_target: None,
        };
        assert!(first.check(&first.path, Some(reused.clone())).is_err());
        assert!(first.check(Path::new("moved"), Some(reused)).is_ok());
        assert!(!first.same_entry(&listed(Some(2), at(200))));
        assert!(!first.same_entry(&listed(Some(3), at(100))));
        assert!(!first.same_entry(&listed(None, at(200))));
        assert!(first.same_entry(&listed(Some(2), None)));
        assert!(first.same_entry(&listed(None, None)));
        let mut written = first.clone();
        written.ls.mtime = stamp(at(400));
        assert!(first.same_entry(&written));
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "the test thread waits for the pool")]
    fn the_parent_row_at_a_host_root_stays_on_that_host() {
        let root = PathBuf::from("/ssh:example:/");
        let raw = RawDir {
            dir: root.clone(),
            prefix: String::new(),
            depth: 0,
            listed: vec![],
            links: vec![],
            targets: vec![],
            dots: Some((Stat::default(), Stat::default())),
        };
        let mut ids = HostIds::default();
        raw.ids(&mut ids);
        let cpu = CpuPool::new(ned_base::PoolConfig {
            cpu_permits: 1,
            io_workers: 1,
        });
        let vfs = ned_platform::fs::LocalVfs::new(cpu.clone());
        let owners = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(ids.resolve(&cpu, &vfs));
        assert_eq!(raw.into_entries(&owners)[1].path, root);
    }

    #[test]
    fn keys_tell_apart_names_that_differ_only_in_invalid_bytes() {
        let (e9, e8) = (key_of_bytes(b"caf\xe9"), key_of_bytes(b"caf\xe8"));
        assert_eq!(e9, "caf\\xE9");
        assert_eq!(e8, "caf\\xE8");
        assert_eq!(
            String::from_utf8_lossy(b"caf\xe9"),
            String::from_utf8_lossy(b"caf\xe8"),
            "the lossy text is one"
        );
        assert_eq!(key_of(OsStr::new("plain.txt")), "plain.txt");
        assert_eq!(
            key_of(OsStr::new("caf\\xE9")),
            "caf\\\\xE9",
            "a typed backslash is doubled, so it never reads as an escape"
        );
        assert_eq!(key_of_rel(Path::new("sub/x")), "sub/x");
        // On Windows a `\` separates, so the name is two.
        let backslashed = if ned_platform::RUNNING_ON_WINDOWS {
            "sub/caf/x"
        } else {
            "sub/caf\\\\x"
        };
        assert_eq!(key_of_rel(Path::new("sub/caf\\x")), backslashed);
    }
}
