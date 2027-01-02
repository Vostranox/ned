// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Read archives off the core. Rust readers check each ordinal against the listed path
//! in case the archive changed. A bounded channel limits the files awaiting extraction.

use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use ned_base::{CancelToken, ErrorKind, Prio};
use ned_core::command::cancellable;
use ned_core::files::visit::moves::same_entry;
use ned_core::runtime::services::local_zone;
use ned_core::{AsyncCx, CmdError};
use ned_platform::fs::atomic::SparseFile;
use ned_platform::fs::transfer::Destination;
use ned_platform::fs::vfs::{SeekRead, Vfs};
use ned_platform::fs::{Bytes, FileId, FileKind, FileType, ModeBits, Stat, ops, ssh};
use ned_proc::{Capture, ChildContext, ExitStatus, JobError, JobIo, JobSpec, KillPolicy, Owner, Session};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::mpsc;

use super::index::{self, DiskStamp, Format, Index, Member, plain_path};
use crate::attrs::Tools;

/// Limit in-memory reads by uncompressed size. Larger extractions require a staged writer.
pub const MEMBER_LIMIT: u64 = 512 << 20;

/// Only for file systems without partial reads.
const ARCHIVE_LIMIT: u64 = 1 << 30;

const PART: u64 = 512 << 10;

const LISTING_LIMIT: usize = 64 << 20;

const ERROR_LIMIT: usize = 4096;

const PROGRAM: &str = "bsdtar";

/// The locale `bsdtar` runs in: English dates in its listing, whatever the user's, and UTF-8 names.
const LOCALE: &str = "C.UTF-8";

#[derive(Debug)]
pub enum ReadError {
    /// Missing `bsdtar`. Visit as a file.
    Missing,
    /// Visit as a file and report why the archive could not be read.
    Unreadable(CmdError),
    Failed(CmdError),
}

impl From<CmdError> for ReadError {
    fn from(err: CmdError) -> Self {
        ReadError::Failed(err)
    }
}

impl From<ned_core::Reentrant> for ReadError {
    fn from(err: ned_core::Reentrant) -> Self {
        ReadError::Failed(err.into())
    }
}

impl From<ned_base::Cancelled> for ReadError {
    fn from(err: ned_base::Cancelled) -> Self {
        ReadError::Failed(err.into())
    }
}

impl From<ReadError> for CmdError {
    fn from(err: ReadError) -> Self {
        match err {
            ReadError::Missing => CmdError::user(format!("{PROGRAM} is not installed")),
            ReadError::Unreadable(err) | ReadError::Failed(err) => err,
        }
    }
}

fn unreadable(path: &Path, err: &dyn std::fmt::Display) -> CmdError {
    CmdError::user(format!(
        "Cannot read {}: {err}",
        ned_core::files::visit::shown(path)
    ))
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the archive changed since it was listed: g reads it again",
    )
}

async fn open(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<Box<dyn SeekRead>, CmdError> {
    let vfs = Arc::clone(&core.services().vfs);
    let cannot = |err: io::Error| unreadable(path, &err);
    match vfs.open_reader(path).await {
        Err(err) if err.kind() == io::ErrorKind::Unsupported => {}
        opened => return opened.map_err(cannot),
    }
    let len = vfs.stat(path).await.map_err(cannot)?.len;
    cancel.check()?;
    match vfs.read_at(path, 0, PART.min(len)).await {
        Err(err) if err.kind() == io::ErrorKind::Unsupported => {
            let whole = vfs.read_max(path, ARCHIVE_LIMIT).await.map_err(cannot)?;
            Ok(Box::new(io::Cursor::new(whole)))
        }
        first => Ok(Box::new(Parts {
            vfs,
            cancel: cancel.clone(),
            path: path.to_path_buf(),
            len,
            pos: 0,
            part: (0, first.map_err(cannot)?),
        })),
    }
}

/// A seekable reader over `Vfs::read_at`. It blocks waiting for I/O, so use a CPU worker.
struct Parts {
    vfs: Arc<dyn Vfs>,
    cancel: CancelToken,
    path: PathBuf,
    len: u64,
    pos: u64,
    part: (u64, Bytes),
}

impl Read for Parts {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        let (start, part) = &self.part;
        if !(*start..*start + part.len() as u64).contains(&self.pos) {
            self.cancel.check().map_err(io::Error::other)?;
            let start = self.pos / PART * PART;
            let fetch = self.vfs.read_at(&self.path, start, PART.min(self.len - start));
            let bytes = wait(cancellable(&self.cancel, fetch))
                .map_err(|_| io::Error::other(ned_base::Cancelled))??;
            self.part = (start, bytes);
        }
        let (start, part) = &self.part;
        let from = usize::try_from(self.pos - start).unwrap_or(usize::MAX);
        let Some(rest) = part.get(from..).filter(|rest| !rest.is_empty()) else {
            // The file got shorter since it was opened.
            return Ok(0);
        };
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Parts {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.len.checked_add_signed(by),
            SeekFrom::Current(by) => self.pos.checked_add_signed(by),
        };
        self.pos = pos.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "a seek before the start of the file")
        })?;
        Ok(self.pos)
    }
}

struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on a CPU-pool worker, never on the core: a reader waits there for the file system"
)]
fn wait<T>(future: impl Future<Output = T>) -> T {
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
        std::thread::park();
    }
}

fn tar_stream(format: Format, r: Box<dyn SeekRead>, cancel: &CancelToken) -> io::Result<Box<dyn Read>> {
    let decoded: Box<dyn Read> = match format {
        Format::TarGz => Box::new(flate2::read::MultiGzDecoder::new(r)),
        Format::TarZst => Box::new(zstd::stream::read::Decoder::new(r)?),
        Format::Tar | Format::Zip | Format::Program => return Ok(Box::new(r)),
    };
    Ok(Box::new(CancelReader(cancel.clone(), decoded)))
}

/// Check both compressed and decoded reads. Many empty frames may produce
/// no output, and a single compressed page may hold many headers.
struct CancelReader<R>(CancelToken, R);

impl<R: Read> Read for CancelReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // read_exact and read_to_end retry Interrupted.
        self.0.check().map_err(io::Error::other)?;
        self.1.read(buf)
    }
}

impl<R: Seek> Seek for CancelReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.1.seek(pos)
    }
}

pub(super) async fn disk_stamp(core: &AsyncCx, path: &Path) -> Option<DiskStamp> {
    let stat = core.services().vfs.stat(path).await.ok()?;
    Some(((&stat).into(), stat.entry_time))
}

async fn check_source(
    core: &AsyncCx,
    path: &Path,
    index: &Index,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    if index.disk.is_some() && cancellable(cancel, disk_stamp(core, path)).await? != index.disk {
        return Err(unreadable(path, &changed()));
    }
    Ok(())
}

pub async fn read_index(
    core: &AsyncCx,
    path: &Path,
    format: Format,
    cancel: &CancelToken,
) -> Result<Index, ReadError> {
    let disk = cancellable(cancel, disk_stamp(core, path)).await?;
    match index_contents(core, path, format, cancel).await {
        Ok(mut index) => {
            index.disk = disk;
            Ok(index)
        }
        // Falling back to text would replace the reader's diagnostic with the 4 GiB limit.
        Err(err) if disk.is_some_and(|(rev, _)| rev.len >= ned_core::files::visit::MAX_TEXT_BYTES) => {
            Err(ReadError::Failed(err.into()))
        }
        Err(err) => Err(err),
    }
}

async fn index_contents(
    core: &AsyncCx,
    path: &Path,
    format: Format,
    cancel: &CancelToken,
) -> Result<Index, ReadError> {
    let cpu = core.services().cpu.clone();
    let zone = local_zone(&cpu).await;
    if format != Format::Program {
        let r = cancellable(cancel, open(core, path, cancel))
            .await?
            .map_err(ReadError::Unreadable)?;
        // Not on the I/O class: a reader of parts waits for the file system's reads, which run there.
        let read = cpu.run(Prio::Interactive, cancel.clone(), move |tok| {
            let r = CancelReader(tok.clone(), r);
            match format {
                Format::Zip => index::read_zip(r, zone).map(Index::new).map(Some),
                Format::Tar => index::read_tar(r),
                Format::TarGz | Format::TarZst | Format::Program => {
                    index::read_tar_stream(tar_stream(format, Box::new(r), tok)?)
                }
            }
        });
        let result = read.await?;
        cancel.check()?;
        if let Some(index) = result.map_err(|err| ReadError::Unreadable(unreadable(path, &err)))? {
            return Ok(index);
        }
    }
    let out = run(
        core,
        vec!["-tvf".into(), operand(core, path)?],
        path,
        LISTING_LIMIT,
        cancel,
    )
    .await
    .map_err(|err| match err {
        ReadError::Missing if format != Format::Program => {
            ReadError::Failed(unreadable(path, &"sparse PAX tar archives need bsdtar"))
        }
        other => other,
    })?;
    let now = crate::listing::now().secs;
    let listed = !out.trim_ascii().is_empty();
    let parse = |out: Bytes, names: Option<Bytes>| {
        cpu.run(Prio::Interactive, cancel.clone(), move |_| {
            let names = names.as_deref().map(String::from_utf8_lossy);
            index::parse_listing(&String::from_utf8_lossy(&out), zone, now, names.as_deref())
        })
    };
    let members = match parse(out.clone(), None).await? {
        Some(members) => members,
        None => {
            let names = run(
                core,
                vec!["-tf".into(), operand(core, path)?],
                path,
                LISTING_LIMIT,
                cancel,
            )
            .await?;
            parse(out, Some(names))
                .await?
                .ok_or_else(|| ReadError::Unreadable(unreadable(path, &changed())))?
        }
    };
    if listed && members.is_empty() {
        let why = format!("{PROGRAM}'s listing of it does not read as one");
        return Err(ReadError::Unreadable(unreadable(path, &why)));
    }
    let mut index = Index::new(members);
    index.program = true;
    Ok(index)
}

pub async fn read_member(
    core: &AsyncCx,
    (path, format): (&Path, Format),
    index: &Index,
    member: &Member,
    cancel: &CancelToken,
) -> Result<Bytes, CmdError> {
    let source = index.data_of(member).map_err(CmdError::user)?;
    if source.size > MEMBER_LIMIT {
        return Err(too_large(member));
    }
    check_source(core, path, index, cancel).await?;
    if format == Format::Program || index.program {
        let name = source.raw.as_deref().unwrap_or(&source.path);
        let args = vec![
            "-xOf".into(),
            operand(core, path)?,
            "--".into(),
            literal_name(name),
        ];
        let limit = usize::try_from(MEMBER_LIMIT).unwrap_or(usize::MAX);
        let bytes = run(core, args, path, limit, cancel).await?;
        if source.kind == FileType::Regular && bytes.len() as u64 != source.size {
            return Err(unreadable(path, &changed()));
        }
        return Ok(bytes);
    }
    let ordinal = source
        .ordinal
        .ok_or_else(|| CmdError::user(format!("{} holds no data", member.path)))?;
    let expected = source.path.clone();
    let size = source.size;
    let r = cancellable(cancel, open(core, path, cancel)).await??;
    let read = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |tok| {
            let mut out = Vec::new();
            Reader::new(format, r, tok)?.each(&[(ordinal, &expected)], &mut |_, data, _| {
                read_listed(data, &mut out, size).map(|()| true)
            })?;
            Ok::<_, io::Error>(Bytes::from(out))
        });
    read.await?.map_err(|err| unreadable(path, &err))
}

/// A seekable tar can list the full size even when the last member ends early.
/// Read one extra byte to catch a larger replacement at the same ordinal too.
fn read_listed(data: &mut dyn Read, out: &mut Vec<u8>, size: u64) -> io::Result<()> {
    if size > MEMBER_LIMIT {
        return Err(changed());
    }
    data.take(size + 1).read_to_end(out)?;
    if out.len() as u64 != size {
        return Err(changed());
    }
    Ok(())
}

fn too_large(member: &Member) -> CmdError {
    CmdError::user(format!(
        "{} exceeds the {} MiB display limit. Use archive.extract to write it to disk.",
        member.path,
        MEMBER_LIMIT >> 20
    ))
}

/// Index in the request, data and sparse flag. Return false to stop.
type OnData<'a> = dyn FnMut(usize, &mut dyn Read, bool) -> io::Result<bool> + 'a;

enum Reader {
    Zip(zip::ZipArchive<Box<dyn SeekRead>>),
    TarSeek(tar::Archive<Box<dyn SeekRead>>),
    Tar(tar::Archive<Box<dyn Read>>),
}

impl Reader {
    fn new(format: Format, r: Box<dyn SeekRead>, cancel: &CancelToken) -> io::Result<Reader> {
        let r: Box<dyn SeekRead> = Box::new(CancelReader(cancel.clone(), r));
        Ok(match format {
            Format::Zip => Reader::Zip(zip::ZipArchive::new(r).map_err(io::Error::other)?),
            Format::Tar => Reader::TarSeek(tar::Archive::new(r)),
            Format::TarGz | Format::TarZst | Format::Program => {
                Reader::Tar(tar::Archive::new(tar_stream(format, r, cancel)?))
            }
        })
    }

    /// `wanted` must be in ascending archive order for a single pass over tar entries.
    fn each(&mut self, wanted: &[(usize, &str)], f: &mut OnData<'_>) -> io::Result<()> {
        match self {
            Reader::Zip(archive) => {
                for (i, &(at, path)) in wanted.iter().enumerate() {
                    if at >= archive.len() {
                        return Err(changed());
                    }
                    let mut file = archive.by_index(at).map_err(io::Error::other)?;
                    if file.name().ok().as_deref().and_then(plain_path).as_deref() != Some(path) {
                        return Err(changed());
                    }
                    if !f(i, &mut file, false)? {
                        break;
                    }
                }
                Ok(())
            }
            Reader::TarSeek(archive) => walk(archive.entries_with_seek()?, wanted, f),
            Reader::Tar(archive) => walk(archive.entries()?, wanted, f),
        }
    }
}

fn walk<R: Read>(
    entries: tar::Entries<'_, R>,
    wanted: &[(usize, &str)],
    f: &mut OnData<'_>,
) -> io::Result<()> {
    let mut next = wanted.iter().enumerate().peekable();
    for (at, entry) in entries.enumerate() {
        let Some(&(i, &(want, path))) = next.peek() else {
            return Ok(());
        };
        let mut entry = entry?;
        if at != want {
            continue;
        }
        next.next();
        let named = index::tar_key(entry.path()?.as_ref());
        let kind = entry.header().entry_type();
        if named.as_deref() != Some(path)
            || kind.is_hard_link()
            || index::tar_kind(kind) != Some(FileType::Regular)
            || index::sparse_pax(&mut entry)?
        {
            return Err(changed());
        }
        let sparse = kind.is_gnu_sparse();
        if !f(i, &mut entry, sparse)? {
            return Ok(());
        }
    }
    match next.peek() {
        Some(_) => Err(changed()),
        None => Ok(()),
    }
}

#[derive(Clone, Debug)]
pub struct Extract {
    pub member: Member,
    pub to: PathBuf,
}

/// Only a directory chosen by the user may be resolved through a link.
#[derive(Clone, Copy)]
pub enum Directory<'a> {
    Chosen(&'a Path),
    Derived(&'a Path),
}

impl<'a> Directory<'a> {
    pub(super) fn path(self) -> &'a Path {
        match self {
            Self::Chosen(path) | Self::Derived(path) => path,
        }
    }

    pub(super) async fn exists(self, vfs: &dyn Vfs, cancel: &CancelToken) -> Result<bool, CmdError> {
        let lookup = match self {
            Self::Chosen(path) => vfs.stat(path),
            Self::Derived(path) => vfs.lstat(path),
        };
        self.check(cancellable(cancel, lookup).await?)
    }

    fn check(self, found: io::Result<Stat>) -> Result<bool, CmdError> {
        let path = self.path();
        let Some(stat) = ned_platform::fs::if_present(found).map_err(|err| cannot_write(path, &err))? else {
            return Ok(false);
        };
        if stat.kind != FileKind::Dir || matches!(self, Self::Derived(_)) && stat.is_link() {
            return Err(cannot_write(path, &io::ErrorKind::NotADirectory.into()));
        }
        Ok(true)
    }
}

async fn check_directories<'a>(
    vfs: &dyn Vfs,
    root: Directory<'_>,
    items: impl IntoIterator<Item = &'a Extract>,
    cancel: &CancelToken,
) -> Result<FxHashSet<PathBuf>, CmdError> {
    cancel.check()?;
    root.exists(vfs, cancel).await?;
    cancel.check()?;
    let into = root.path();
    let mut levels = Vec::<FxHashSet<PathBuf>>::new();
    for item in items {
        let invalid = || CmdError::user(format!("Invalid extraction path: {}", item.to.display()));
        let relative = item.to.strip_prefix(into).map_err(|_| invalid())?;
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|p| !matches!(p, std::path::Component::Normal(_)))
        {
            return Err(invalid());
        }
        let dirs = if item.member.is_dir() {
            relative
        } else {
            relative.parent().ok_or_else(invalid)?
        };
        let mut path = into.to_owned();
        for (depth, part) in dirs.iter().enumerate() {
            path.push(part);
            if levels.len() == depth {
                levels.push(FxHashSet::default());
            }
            levels[depth].insert(path.clone());
        }
    }
    let mut existing = FxHashSet::default();
    // Check each parent before querying its children, so even a lookup cannot follow a link below it.
    for level in levels {
        let paths: Vec<_> = level.into_iter().collect();
        let results = lookup(vfs, &paths, cancel).await?;
        for (path, result) in paths.iter().zip(results) {
            if Directory::Derived(path).check(result)? {
                existing.insert(path.clone());
            }
        }
    }
    Ok(existing)
}

async fn lookup(
    vfs: &dyn Vfs,
    paths: &[PathBuf],
    cancel: &CancelToken,
) -> Result<Vec<io::Result<Stat>>, CmdError> {
    cancel.check()?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let results = cancellable(cancel, vfs.lstat_many_checked(paths.to_vec()))
        .await?
        .map_err(|err| cannot_write(&paths[0], &err))?;
    cancel.check()?;
    if results.len() != paths.len() {
        return Err(cannot_write(
            &paths[0],
            &io::Error::other("incomplete file metadata"),
        ));
    }
    Ok(results)
}

pub type Approved = FxHashMap<PathBuf, Destination>;

/// Other inputs and outputs in a mixed `dir.compress` batch. A later
/// extraction must preserve the only copy of a file already gzipped.
#[derive(Debug, Default)]
pub(crate) struct Reserved {
    exact: FxHashSet<PathBuf>,
    by_name: FxHashMap<OsString, FxHashMap<PathBuf, PathBuf>>,
}

fn folded(name: &std::ffi::OsStr) -> OsString {
    name.to_str()
        .map_or_else(|| name.to_ascii_lowercase(), |s| s.to_lowercase().into())
}

impl Reserved {
    /// Resolve the parent once per directory, leaving final links distinct.
    pub(crate) fn reserve(&mut self, parent: &Path, path: &Path) {
        if let Some(name) = path.file_name() {
            let real = parent.join(name);
            self.exact.insert(real.clone());
            self.by_name
                .entry(folded(name))
                .or_default()
                .insert(parent.to_owned(), real);
        }
    }

    async fn check(
        &self,
        vfs: &dyn Vfs,
        root: &Path,
        items: &[Extract],
        cancel: &CancelToken,
    ) -> Result<(), CmdError> {
        let mut parents = FxHashMap::default();
        let mut checked = FxHashSet::default();
        for item in items {
            // A staged subtree may move intact. Check its top name too, as
            // well as each existing parent into which members would merge.
            for path in item.to.ancestors() {
                if Some(path) == root.parent() || !checked.insert(path) {
                    break;
                }
                let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                    break;
                };
                let Some(candidates) = self.by_name.get(&folded(name)) else {
                    continue;
                };
                if let std::collections::hash_map::Entry::Vacant(entry) = parents.entry(parent) {
                    let real =
                        ned_platform::fs::if_present(cancellable(cancel, vfs.canonicalize(parent)).await?)
                            .map_err(|err| cannot_write(path, &err))?;
                    entry.insert(real);
                }
                let Some(real) = &parents[parent] else { continue };
                let Some(other) = candidates.get(real) else {
                    continue;
                };
                let target = real.join(name);
                if self.exact.contains(&target)
                    || cancellable(cancel, same_entry(vfs, other, &target)).await?
                {
                    return Err(cannot_write(
                        path,
                        &io::Error::other("another input or output of this compression"),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Prefer the host's tar for compressed tar files. GNU tar can use xz even
/// where there is no bsdtar. Keep the standalone extractors for other hosts.
pub(super) async fn stage_archive(
    core: &AsyncCx,
    tools: &crate::attrs::Tools,
    archive: &Path,
    format: Format,
    stage: &Path,
) -> Result<Option<PathBuf>, CmdError> {
    let input = operand(core, archive)?;
    let ext = archive.extension().unwrap_or_default();
    let alternate = if ext.eq_ignore_ascii_case("7z") {
        Some(("7z", vec!["x".into(), "-aos".into()]))
    } else if ext.eq_ignore_ascii_case("rar") {
        Some(("unrar", vec!["x".into(), "-o-".into()]))
    } else if format == Format::Zip {
        Some(("unzip", vec!["-n".into()]))
    } else {
        None
    };
    // A root directory entry can set the mode of ".". Keep its parent private.
    let out = stage.join("contents");
    create_dir(core, &out).await?;
    // dir.archive_program may be a preview-only lister.
    let args = vec!["-xkf".into(), input.clone()];
    let unpacked = if alternate.is_some() {
        tools.run_program(PROGRAM, PROGRAM.into(), args, &out, None).await
    } else {
        tools.run("tar", args, &out).await
    };
    tools.cancel.check()?;
    if unpacked.is_ok() {
        return Ok(Some(out));
    }
    if let Some((program, mut args)) = alternate {
        let out = stage.join("alternate");
        create_dir(core, &out).await?;
        args.push(input);
        let unpacked = tools.run(program, args, &out).await;
        tools.cancel.check()?;
        if unpacked.is_ok() {
            return Ok(Some(out));
        }
    } else if matches!(format, Format::Tar | Format::TarGz | Format::TarZst)
        && !ssh::is_remote(archive)
        && let Ok(reader) = cancellable(&tools.cancel, tools.vfs.open_reader(archive)).await?
    {
        // GNU tar may lack the zstd executable. The bundled decoder and tar
        // reader can still unpack locally without splitting hard links.
        let out = stage.join("tar");
        create_dir(core, &out).await?;
        let target = out.clone();
        let cancel = tools.cancel.clone();
        // Wait for the writer to stop before cleaning up its directory.
        let unpacked = tools
            .cpu
            .run(Prio::Io, CancelToken::never(), move |_| {
                unpack_tar(format, reader, &target, &cancel)
            })
            .await?;
        tools.cancel.check()?;
        if unpacked.is_ok() {
            return Ok(Some(out));
        }
    }
    // Keep the built-in readers on hosts without the required decompressor.
    Ok(None)
}

/// Filter headers before the tar reader can turn an unsupported entry into
/// an empty file. Apply directory dates and modes after their children.
fn unpack_tar(
    format: Format,
    reader: Box<dyn SeekRead>,
    target: &Path,
    cancel: &CancelToken,
) -> io::Result<()> {
    let reader = Box::new(CancelReader(cancel.clone(), reader));
    let mut archive = tar::Archive::new(tar_stream(format, reader, cancel)?);
    let mut dirs = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        if index::sparse_pax(&mut entry)? {
            return Err(io::ErrorKind::Unsupported.into());
        }
        match index::tar_kind(entry.header().entry_type()) {
            Some(FileType::Dir) => dirs.push(entry),
            Some(_) => {
                entry.unpack_in(target)?;
            }
            None => {}
        }
    }
    dirs.sort_by_key(|entry| std::cmp::Reverse(entry.path_bytes().len()));
    for mut dir in dirs {
        cancel.check().map_err(io::Error::other)?;
        dir.unpack_in(target)?;
    }
    if format != Format::Tar {
        index::finish_tar(archive.into_inner())?;
    }
    Ok(())
}

/// A keep-existing tool can silently merge two names on a case-insensitive
/// volume. Check every ZIP path, including implicit directories, before consent.
pub(super) async fn matches_zip(
    tools: &crate::attrs::Tools,
    root: &Path,
    index: &Index,
) -> Result<bool, CmdError> {
    let mut dirs = vec![String::new()];
    let mut found = 0;
    while let Some(prefix) = dirs.pop() {
        let dir = root.join(&prefix);
        let entries = cancellable(&tools.cancel, tools.vfs.list_dir(&dir))
            .await?
            .map_err(|err| unreadable(&dir, &err))?;
        for entry in entries {
            let Some(name) = entry.name.to_str() else {
                return Ok(false);
            };
            let path = format!("{prefix}{name}");
            let Some(member) = index.get(&path) else {
                return Ok(false);
            };
            if member.kind != entry.stat.file_type() {
                return Ok(false);
            }
            if member.kind == FileType::Symlink {
                let Some(target) = &member.link else {
                    return Ok(false);
                };
                if entry.link_target.as_deref().map(Path::as_os_str) != Some(OsStr::new(target)) {
                    return Ok(false);
                }
            }
            if entry.stat.kind == FileKind::Dir && !entry.stat.is_link() {
                dirs.push(format!("{path}/"));
            }
            found += 1;
        }
    }
    Ok(found == index.len())
}

/// Host extractors can create FIFOs and devices which the archive index skips.
/// Keep the recursive walk on the archive's host, without following symlinks.
pub(super) async fn filter_stage(tools: &crate::attrs::Tools, root: &Path) -> Result<(), CmdError> {
    let result = if ssh::is_remote(root) {
        let args = [
            ".", "!", "-type", "f", "!", "-type", "d", "!", "-type", "l", "-exec", "rm", "-f", "{}", "+",
        ];
        tools
            .run("find", args.into_iter().map(OsString::from).collect(), root)
            .await
    } else {
        let dir = root.to_owned();
        let cancel = tools.cancel.clone();
        tools
            .cpu
            .run(Prio::Io, CancelToken::never(), move |_| {
                ops::remove_staged_specials(&dir, &cancel)
            })
            .await?
    };
    tools.cancel.check()?;
    result.map_err(|err| cannot_write(root, &err))
}

/// A whole archive is unpacked privately on its host. New subtrees can move
/// intact, preserving hard links, directory permissions and modification times.
/// Only descend where two real directories have to merge.
pub(super) async fn staged_targets(
    vfs: &dyn Vfs,
    stage: &Path,
    into: &Path,
    cancel: &CancelToken,
) -> Result<Vec<Extract>, CmdError> {
    let mut pending = vec![PathBuf::new()];
    let mut items = Vec::new();
    while let Some(relative) = pending.pop() {
        cancel.check()?;
        let dir = ned_platform::remote::names::join_reported(stage, &relative);
        // Only merged directories are emptied. The archived mode belongs to
        // the private source, not the existing destination directory.
        let stat = cancellable(cancel, vfs.lstat(&dir))
            .await?
            .map_err(|err| unreadable(&dir, &err))?;
        if stat.kind != FileKind::Dir || stat.is_link() {
            return Err(cannot_write(&dir, &io::ErrorKind::NotADirectory.into()));
        }
        if stat.mode & 0o700 != 0o700 && vfs.attributes(&dir).modes == ModeBits::Unix {
            vfs.set_permissions(&dir, stat.mode | 0o700)
                .await
                .map_err(|err| cannot_write(&dir, &err))?;
        }
        let entries = cancellable(cancel, vfs.list_dir(&dir))
            .await?
            .map_err(|err| unreadable(&dir, &err))?;
        let mut dirs = Vec::new();
        for entry in entries {
            let mut to = ned_platform::remote::names::join_reported(into, &relative);
            ned_platform::remote::names::push_host_name(&mut to, &entry.name);
            if entry.stat.kind == FileKind::Dir && !entry.stat.is_link() {
                dirs.push(to);
            } else if matches!(entry.stat.kind, FileKind::File | FileKind::Symlink) {
                items.push(Extract {
                    member: Member {
                        kind: entry.stat.file_type(),
                        ..Member::default()
                    },
                    to,
                });
            }
        }
        let results = lookup(vfs, &dirs, cancel).await?;
        for (to, result) in dirs.into_iter().zip(results) {
            match result {
                Ok(stat) if stat.kind == FileKind::Dir && !stat.is_link() && !stage.starts_with(&to) => {
                    pending.push(
                        to.strip_prefix(into)
                            .map_err(|err| unreadable(&to, &err))?
                            .to_owned(),
                    );
                }
                Ok(_) => return Err(cannot_write(&to, &io::ErrorKind::NotADirectory.into())),
                Err(err) if err.kind() == io::ErrorKind::NotFound => items.push(Extract {
                    member: Member {
                        kind: FileType::Dir,
                        ..Member::default()
                    },
                    to,
                }),
                Err(err) => return Err(cannot_write(&to, &err)),
            }
        }
    }
    Ok(items)
}

type Linked<'a> = FxHashMap<FileId, Vec<(&'a Destination, PathBuf)>>;

async fn publish_links(vfs: &dyn Vfs, links: Linked<'_>, cancel: &CancelToken) -> Result<(), CmdError> {
    for group in links.into_values() {
        cancel.check()?;
        Destination::publish_replacements(vfs, &group)
            .await
            .map_err(|err| cannot_write(group[0].0.path(), &err))?;
    }
    Ok(())
}

pub(super) async fn publish_staged(
    vfs: &dyn Vfs,
    stage: &Path,
    root: Directory<'_>,
    items: &[Extract],
    approved: &Approved,
    cancel: &CancelToken,
) -> Result<usize, CmdError> {
    check_directories(vfs, root, items, cancel).await?;
    cancel.check()?;
    let into = root.path();
    vfs.create_dir_all(into)
        .await
        .map_err(|err| cannot_write(into, &err))?;
    let source = |to: &Path| {
        let relative = to.strip_prefix(into).map_err(|err| unreadable(to, &err))?;
        Ok::<_, CmdError>(ned_platform::remote::names::join_reported(stage, relative))
    };
    // Check the approved entries before installing new names. All the old
    // names of a linked file must be claimed while its link count is intact.
    let mut links = Linked::default();
    for dest in approved.values() {
        cancel.check()?;
        let from = source(dest.path())?;
        if let Some(id) = dest.linked_file() {
            links.entry(id).or_default().push((dest, from));
        } else {
            Destination::publish_replacements(vfs, &[(dest, from)])
                .await
                .map_err(|err| cannot_write(dest.path(), &err))?;
        }
    }
    publish_links(vfs, links, cancel).await?;
    for item in items.iter().filter(|item| !approved.contains_key(&item.to)) {
        cancel.check()?;
        vfs.publish_staged(&source(&item.to)?, &item.to)
            .await
            .map_err(|err| cannot_write(&item.to, &err))?;
    }
    Ok(items.len())
}

pub(super) async fn clean_stage<T>(
    vfs: &dyn Vfs,
    stage: &Path,
    result: Result<T, CmdError>,
) -> Result<T, CmdError> {
    if let Err(err) = vfs.remove_stage(stage).await {
        let left = format!("Could not remove {}: {err}", ned_core::files::visit::shown(stage));
        return Err(CmdError::user(match result {
            Err(err) => format!("{err}. {left}"),
            Ok(_) => left,
        }));
    }
    result
}

/// Inspect the entry itself. Only a missing target needs no overwrite decision.
pub(super) async fn existing(
    vfs: &dyn Vfs,
    archive: &Path,
    root: Directory<'_>,
    items: &[Extract],
    reserved: Option<&Reserved>,
    cancel: &CancelToken,
) -> Result<Approved, CmdError> {
    check_directories(vfs, root, items, cancel).await?;
    if let Some(reserved) = reserved {
        reserved.check(vfs, root.path(), items, cancel).await?;
    }
    let paths: Vec<_> = items
        .iter()
        .filter(|item| !item.member.is_dir())
        .map(|item| item.to.clone())
        .collect();
    let results = lookup(vfs, &paths, cancel).await?;
    // The overwrite prompt covers a count of files. Never let it include the
    // archive being read, even through a different spelling of its directory.
    let source = if ssh::same_host(archive, root.path()) && results.iter().any(Result::is_ok) {
        cancellable(cancel, vfs.stat(archive))
            .await?
            .map_err(|err| unreadable(archive, &err))?
            .id
    } else {
        None
    };
    let mut existing = Approved::default();
    for (path, result) in paths.into_iter().zip(results) {
        if let Some(entry) = ned_platform::fs::if_present(result).map_err(|err| cannot_write(&path, &err))? {
            if path == archive || source.is_some() && entry.id == source {
                return Err(cannot_write(
                    &path,
                    &io::Error::other("would replace the source archive"),
                ));
            }
            let dest = cancellable(cancel, Destination::from_lookup(vfs, path.clone(), Some(entry)))
                .await?
                .map_err(|err| cannot_write(&path, &err))?;
            existing.insert(path, dest);
        }
    }
    Ok(existing)
}

enum Written {
    File(PathBuf, Bytes, u32, i64),
    /// A file staged in blocks on the output volume, ready to publish.
    Sparse(PathBuf, SparseFile, i64),
    Link(PathBuf, PathBuf),
    HardLink(PathBuf, PathBuf),
}

impl Extract {
    fn file(&self, bytes: Bytes) -> Written {
        Written::File(self.to.clone(), bytes, self.member.mode, self.member.mtime)
    }
}

/// Archive ordinal, path and all destinations sharing the same bytes.
type Wanted = (usize, String, Vec<Extract>);

/// Replacements go into a private directory first. Keep the original paths and
/// identities out of the archiver's hands, even when bsdtar writes the files.
struct Outputs<'a> {
    tools: Tools,
    existing: FxHashSet<PathBuf>,
    stage: Option<PathBuf>,
    replacements: FxHashMap<PathBuf, &'a Destination>,
}

impl Outputs<'_> {
    // Linked destinations stay in staging until every name can be claimed together.
    fn individual(&self, path: &Path) -> Option<&Destination> {
        self.replacements
            .get(path)
            .copied()
            .filter(|dest| dest.linked_file().is_none())
    }

    async fn publish(&self, vfs: &dyn Vfs, path: &Path, cancel: &CancelToken) -> Result<(), CmdError> {
        cancel.check()?;
        if let Some(dest) = self.individual(path) {
            dest.move_from(vfs, path)
                .await
                .map_err(|err| cannot_write(dest.path(), &err))?;
        }
        Ok(())
    }
}

/// Only approved entries may be replaced. A failure leaves earlier writes in place.
pub async fn extract(
    core: &AsyncCx,
    (path, format): (&Path, Format),
    (root, index): (Directory<'_>, &Index),
    mut items: Vec<Extract>,
    approved: &Approved,
    cancel: &CancelToken,
) -> Result<usize, CmdError> {
    // The destination may have changed while an overwrite prompt was open.
    let vfs = &*core.services().vfs;
    let existing = check_directories(vfs, root, &items, cancel).await?;
    cancel.check()?;
    if items.is_empty() {
        return Ok(0);
    }
    check_source(core, path, index, cancel).await?;
    // Check every selected name and hard-link target before creating files.
    // The native readers select an ordinal, but bsdtar only accepts names.
    if index.program {
        for item in &items {
            index.data_of(&item.member).map_err(CmdError::user)?;
        }
    }
    let into = root.path();
    let mut outputs = Outputs {
        tools: Tools::of(core, cancel),
        existing,
        stage: None,
        replacements: FxHashMap::default(),
    };
    let mut links = Linked::default();
    if !approved.is_empty() {
        let stage = crate::compress::create_stage(&outputs.tools, into)
            .await
            .map_err(|err| cannot_write(into, &err))?;
        for item in &mut items {
            if let Some(dest) = approved.get(&item.to)
                && let Ok(relative) = item.to.strip_prefix(into)
            {
                item.to = stage.join(relative);
                outputs.replacements.insert(item.to.clone(), dest);
                if let Some(id) = dest.linked_file() {
                    links.entry(id).or_default().push((dest, item.to.clone()));
                }
            }
        }
        outputs.stage = Some(stage);
    }
    let result = if format == Format::Program || index.program {
        extract_with_program(core, path, (root, index), &items, &outputs, cancel).await
    } else {
        extract_members(core, (path, format), (into, index), items, &outputs, cancel).await
    };
    if let Some(stage) = outputs.stage {
        let result = match result {
            Ok(count) => publish_links(vfs, links, cancel).await.map(|()| count),
            Err(err) => Err(err),
        };
        return clean_stage(vfs, &stage, result).await;
    }
    result
}

/// Write symlinks last so `Out/file` cannot follow `out` on a case-insensitive disk.
async fn extract_members(
    core: &AsyncCx,
    (path, format): (&Path, Format),
    (into, index): (&Path, &Index),
    items: Vec<Extract>,
    outputs: &Outputs<'_>,
    cancel: &CancelToken,
) -> Result<usize, CmdError> {
    let mut files: Vec<(usize, String, Extract)> = Vec::new();
    let mut links = Vec::new();
    let mut directories = Vec::new();
    let tools = &outputs.tools;
    let host = || {
        tools
            .hosts
            .as_deref()
            .ok_or_else(|| cannot_write(into, &io::ErrorKind::NotConnected.into()))
    };
    let mut written = 0;
    let mut created = FxHashSet::default();
    for mut item in items {
        cancel.check()?;
        let dir = item.to.parent().unwrap_or(into);
        if created.insert(dir.to_owned()) {
            create_dir(core, dir).await?;
            cancel.check()?;
        }
        if item.member.is_dir() {
            if !outputs.existing.contains(&item.to) {
                let path = item.to.clone();
                let result = if ssh::is_remote(&path) {
                    host()?.create_private_dir(path).await
                } else {
                    tools
                        .cpu
                        .run(Prio::Io, cancel.clone(), move |_| {
                            ops::create_private_dir(&path)?;
                            ned_platform::fs::local::entry_id(&path)
                        })
                        .await?
                };
                let id = result.map_err(|err| cannot_write(&item.to, &err))?;
                created.insert(item.to.clone());
                directories.push((item, id));
            }
            written += 1;
            continue;
        }
        if let (FileType::Symlink, Some(target)) = (item.member.kind, &item.member.link) {
            links.push((item.to, PathBuf::from(index.native_name(target))));
            continue;
        }
        let source = index.data_of(&item.member).map_err(CmdError::user)?;
        let at = source
            .ordinal
            .ok_or_else(|| CmdError::user(format!("{} holds no data", item.member.path)))?;
        // A hard link's own tar header describes zero bytes.
        let (name, size, mode, time) = (source.path.clone(), source.size, source.mode, source.mtime);
        item.member.size = size;
        item.member.mode = mode;
        item.member.mtime = time;
        files.push((at, name, item));
    }
    if !files.is_empty() {
        written += extract_files(core, (path, format), files, outputs, cancel).await?;
    }
    // Create deeper links first so no parent can already be an archive link.
    links.sort_by_key(|(to, _)| std::cmp::Reverse(to.components().count()));
    for (to, target) in links {
        write(core, Written::Link(to, target), outputs, cancel).await?;
        written += 1;
    }
    // Parents precede children in the index. Seal them only once their contents are complete.
    for (item, id) in directories.into_iter().rev() {
        cancel.check()?;
        let mode = item.member.mode & 0o777 & !ned_platform::umask();
        let time = crate::attrs::from_seconds(item.member.mtime);
        let path = item.to.clone();
        let result = if ssh::is_remote(&path) {
            let stamp = time
                .map(|_| crate::attrs::touch_digits(item.member.mtime))
                .unwrap_or_default();
            host()?.finish_directory(path, id, stamp, mode).await
        } else {
            tools
                .cpu
                .run(Prio::Io, cancel.clone(), move |_| {
                    ops::finish_directory(&path, &id, time, mode)
                })
                .await?
        };
        result.map_err(|err| cannot_write(&item.to, &err))?;
    }
    Ok(written)
}

async fn extract_files(
    core: &AsyncCx,
    (path, format): (&Path, Format),
    mut files: Vec<(usize, String, Extract)>,
    outputs: &Outputs<'_>,
    cancel: &CancelToken,
) -> Result<usize, CmdError> {
    files.sort_by_key(|(at, _, _)| *at);
    let mut groups: Vec<Wanted> = Vec::new();
    for (at, path, item) in files {
        match groups.last_mut() {
            Some((last, _, items)) if *last == at => items.push(item),
            _ => groups.push((at, path, vec![item])),
        }
    }
    let r = cancellable(cancel, open(core, path, cancel)).await??;
    cancel.check()?;
    let (tx, mut rx) = mpsc::channel::<io::Result<Written>>(2);
    // The producer waits for VFS reads and writes, so keep it off the I/O pool.
    let vfs = Arc::clone(&core.services().vfs);
    let job = core
        .services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |tok| {
            produce(format, r, &groups, &tx, tok, &*vfs);
        });
    let mut written = 0;
    let mut failed = None;
    while let Some(next) = cancellable(cancel, rx.recv()).await? {
        cancel.check()?;
        let done = match next {
            Ok(w) => write(core, w, outputs, cancel).await,
            Err(err) => Err(unreadable(path, &err)),
        };
        match done {
            Ok(()) => written += 1,
            Err(err) => {
                failed = Some(err);
                break;
            }
        }
    }
    // After a write failure, unblock the producer before waiting for it.
    drop(rx);
    job.await?;
    cancel.check()?;
    failed.map_or(Ok(written), Err)
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on a CPU-pool worker, never on the core: it waits while the writer catches up"
)]
fn produce(
    format: Format,
    r: Box<dyn SeekRead>,
    groups: &[Wanted],
    tx: &mpsc::Sender<io::Result<Written>>,
    tok: &CancelToken,
    vfs: &dyn Vfs,
) {
    let wanted: Vec<(usize, &str)> = groups.iter().map(|(at, path, _)| (*at, path.as_str())).collect();
    let read = Reader::new(format, r, tok).and_then(|mut reader| {
        reader.each(&wanted, &mut |i, data, sparse| {
            let (first, others) = groups[i].2.split_first().ok_or_else(changed)?;
            let data_file = if sparse || first.member.size > MEMBER_LIMIT {
                read_sparse(vfs, first, data, tok)?
            } else {
                let mut bytes = Vec::with_capacity(usize::try_from(first.member.size).unwrap_or(0));
                read_listed(data, &mut bytes, first.member.size)?;
                first.file(bytes.into())
            };
            // Each ordinal has one data file. Write it before linking any other selected name.
            let links = others
                .iter()
                .map(|i| Written::HardLink(i.to.clone(), first.to.clone()));
            for file in std::iter::once(data_file).chain(links) {
                if tok.is_cancelled() || tx.blocking_send(Ok(file)).is_err() {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    });
    if let Err(err) = read {
        let _ = tx.blocking_send(Err(err));
    }
}

/// Stage sparse data where supported, otherwise buffer a bounded dense file.
fn read_sparse(
    vfs: &dyn Vfs,
    item: &Extract,
    data: &mut dyn Read,
    cancel: &CancelToken,
) -> io::Result<Written> {
    let check = || cancel.check().map_err(|_| io::ErrorKind::Interrupted);
    check()?;
    let mut staged = match wait(vfs.stage_sparse(&item.to, item.member.mode)) {
        Ok(file) => Some(file),
        Err(err) if err.kind() == io::ErrorKind::Unsupported => {
            if item.member.size > MEMBER_LIMIT {
                return Err(io::Error::other(format!(
                    "{} is too large to buffer here. Extract it with bsdtar",
                    item.member.path
                )));
            }
            None
        }
        Err(err) => return Err(err),
    };
    let mut bytes = Vec::new();
    let mut block = vec![0; 64 << 10];
    let mut remaining = item.member.size;
    loop {
        check()?;
        let n = data.read(&mut block)?;
        if n == 0 {
            break;
        }
        remaining = remaining.checked_sub(n as u64).ok_or_else(changed)?;
        if let Some(file) = &mut staged {
            check()?;
            file.append(&block[..n])?;
        } else {
            bytes.extend_from_slice(&block[..n]);
        }
    }
    if remaining != 0 {
        return Err(changed());
    }
    Ok(match staged {
        Some(file) => Written::Sparse(item.to.clone(), file, item.member.mtime),
        None => item.file(bytes.into()),
    })
}

async fn create_dir(core: &AsyncCx, dir: &Path) -> Result<(), CmdError> {
    core.services()
        .vfs
        .create_dir_all(dir)
        .await
        .map_err(|err| cannot_write(dir, &err))
}

fn cannot_write(path: &Path, err: &io::Error) -> CmdError {
    CmdError::user(format!(
        "Cannot write {}: {err}",
        ned_core::files::visit::shown(path)
    ))
}

async fn restore_time(tools: &Tools, path: &Path, secs: i64) -> Result<(), CmdError> {
    if let Some(time) = crate::attrs::from_seconds(secs) {
        tools
            .set_modified(path, time)
            .await
            .map_err(|err| cannot_write(path, &err))?;
    }
    Ok(())
}

async fn write(
    core: &AsyncCx,
    w: Written,
    outputs: &Outputs<'_>,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    let vfs = &*core.services().vfs;
    cancel.check()?;
    let (to, secs) = match w {
        Written::File(to, bytes, mode, secs) => {
            let result = if outputs.replacements.contains_key(&to) {
                vfs.write_new(&to, bytes, mode).await
            } else {
                vfs.write_exclusive_buffered(&to, bytes, mode).await
            };
            result.map_err(|err| cannot_write(&to, &err))?;
            (to, secs)
        }
        Written::Sparse(to, file, secs) => {
            core.services()
                .cpu
                .run(Prio::Io, cancel.clone(), move |tok| {
                    tok.check().map_err(|_| io::ErrorKind::Interrupted)?;
                    file.publish(false)
                })
                .await?
                .map_err(|err| cannot_write(&to, &err))?;
            (to, secs)
        }
        Written::HardLink(to, first) => {
            let from = outputs
                .individual(&first)
                .map_or(first.as_path(), Destination::path);
            let result = match vfs.hard_link(from, &to).await {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Unsupported | io::ErrorKind::CrossesDevices
                    ) =>
                {
                    let opts = ned_platform::fs::CopyOpts {
                        preserve: true,
                        ..Default::default()
                    };
                    vfs.copy_cancellable(from, &to, opts, cancel.clone())
                        .await
                        .map(drop)
                }
                result => result,
            };
            result.map_err(|err| cannot_write(&to, &err))?;
            return outputs.publish(vfs, &to, cancel).await;
        }
        Written::Link(to, target) => {
            vfs.symlink(&target, &to)
                .await
                .map_err(|err| cannot_write(&to, &err))?;
            return outputs.publish(vfs, &to, cancel).await;
        }
    };
    restore_time(&outputs.tools, &to, secs).await?;
    outputs.publish(vfs, &to, cancel).await
}

/// Run `bsdtar -x` separately for each strip count and overwrite decision. Copy a hard link's
/// bytes when the same run cannot create its target first.
async fn extract_with_program(
    core: &AsyncCx,
    path: &Path,
    (directory, index): (Directory<'_>, &Index),
    items: &[Extract],
    outputs: &Outputs<'_>,
    cancel: &CancelToken,
) -> Result<usize, CmdError> {
    let into = directory.path();
    if !crate::jobs::same_host(path, into) {
        return Err(CmdError::user(
            "Archive and extraction directory are on different hosts",
        ));
    }
    // Implicit directories have no archive entry to extract.
    let mut entries: Vec<_> = items.iter().filter(|i| i.member.ordinal.is_some()).collect();
    // bsdtar processes entries in archive order. A link copied separately cannot be the
    // target of a later link in a run, even when the two have the same overwrite decision.
    let has_links = entries.iter().any(|i| i.member.hard_link.is_some());
    if has_links {
        entries.sort_unstable_by_key(|i| i.member.ordinal);
    }
    let mut run_by_path = FxHashMap::default();
    let mut alone = Vec::new();
    let mut runs: Vec<(usize, &Path, Vec<&Extract>)> = Vec::new();
    for item in entries {
        let raw = item.member.raw.as_deref().unwrap_or(&item.member.path);
        let root = outputs
            .stage
            .as_deref()
            .filter(|_| outputs.replacements.contains_key(&item.to))
            .unwrap_or(into);
        let strip = strip_of(raw, item.to.strip_prefix(root).unwrap_or(&item.to));
        if item
            .member
            .hard_link
            .as_deref()
            .is_some_and(|target| run_by_path.get(target) != Some(&(strip, root)))
        {
            alone.push(item);
            continue;
        }
        if has_links {
            run_by_path.insert(item.member.path.as_str(), (strip, root));
        }
        match runs.iter_mut().find(|(s, dir, _)| *s == strip && *dir == root) {
            Some((_, _, group)) => group.push(item),
            None => runs.push((strip, root, vec![item])),
        }
    }
    let archive = operand(core, path)?;
    cancel.check()?;
    create_dir(core, into).await?;
    runs.sort_by_key(|(_, root, _)| *root == into);
    for (strip, root, group) in runs {
        cancel.check()?;
        let mut args: Vec<OsString> = vec![
            "-xf".into(),
            archive.clone(),
            "-C".into(),
            operand(core, root)?,
            "-k".into(),
            "--no-recursion".into(),
        ];
        if strip > 0 {
            args.extend(["--strip-components".into(), strip.to_string().into()]);
        }
        run_with_members(core, args, path, into, &group, cancel).await?;
        if root != into {
            for item in group {
                outputs.publish(&*core.services().vfs, &item.to, cancel).await?;
            }
        }
    }
    // On a case-insensitive disk a newly created link may now match a parent directory.
    if !alone.is_empty() {
        check_directories(&*core.services().vfs, directory, alone.iter().copied(), cancel).await?;
    }
    for item in alone {
        let bytes = read_member(core, (path, Format::Program), index, &item.member, cancel).await?;
        if let Some(parent) = item.to.parent() {
            cancel.check()?;
            create_dir(core, parent).await?;
        }
        write(core, item.file(bytes), outputs, cancel).await?;
    }
    cancel.check()?;
    Ok(items.len())
}

/// In extract mode bsdtar can open `-T -` as a file named "-". Keep the list
/// on the extraction host, separate from the files the archive can write.
async fn run_with_members(
    core: &AsyncCx,
    mut args: Vec<OsString>,
    path: &Path,
    into: &Path,
    group: &[&Extract],
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    let tools = crate::attrs::Tools::of(core, cancel);
    let stage = crate::compress::create_stage(&tools, into)
        .await
        .map_err(|err| cannot_write(into, &err))?;
    let result = async {
        let list = stage.join("members");
        cancel.check()?;
        tools
            .vfs
            .write_exclusive_buffered(&list, member_list(group), 0o600)
            .await
            .map_err(|err| cannot_write(&list, &err))?;
        args.extend(["--null".into(), "-T".into(), operand(core, &list)?]);
        run(core, args, path, ERROR_LIMIT, cancel).await?;
        Ok(())
    }
    .await;
    clean_stage(&*tools.vfs, &stage, result).await
}

fn member_list(group: &[&Extract]) -> Bytes {
    let mut names = Vec::new();
    for item in group {
        let name = item.member.raw.as_deref().unwrap_or(&item.member.path);
        names.extend_from_slice(literal_name(name).as_encoded_bytes());
        names.push(0);
    }
    names.into()
}

/// bsdtar treats each member name as a glob, including in a file list.
fn literal_name(name: &str) -> OsString {
    let mut pattern = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '\\' | '*' | '?' | '[') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.into()
}

/// `bsdtar --strip-components` counts the leading `.` in `./a/b`.
fn strip_of(raw: &str, kept: &Path) -> usize {
    let components = raw.split('/').filter(|c| !c.is_empty()).count();
    components.saturating_sub(kept.components().count())
}

fn operand(core: &AsyncCx, path: &Path) -> Result<OsString, CmdError> {
    let home = core.read(|r| {
        crate::jobs::home(
            ned_core::files::remote::hosts(r.editor()).map(AsRef::as_ref),
            path,
        )
    })?;
    crate::jobs::operand(path, home.as_deref()).map_err(|err| unreadable(path, &err))
}

async fn run(
    core: &AsyncCx,
    args: Vec<OsString>,
    path: &Path,
    limit: usize,
    cancel: &CancelToken,
) -> Result<Bytes, ReadError> {
    let services = core.services();
    let spec = JobSpec {
        program: services.env.program(PROGRAM.as_ref()),
        args,
        cwd: ned_platform::fs::ssh::parent(path)
            .ok_or_else(|| ReadError::Unreadable(unreadable(path, &io::ErrorKind::InvalidInput)))?,
        context: ChildContext::Job,
        extra_env: vec![("LC_ALL".into(), Some(LOCALE.into()))],
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit },
            stderr: Capture::Collect { limit: ERROR_LIMIT },
        },
        input: None,
        label: format!("{PROGRAM} {}", path.display()),
        session: Session::Group,
        owner: Owner::Feature("dir"),
        kill: KillPolicy::immediate(),
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    let finished = match services.jobs.run(spec).await {
        Err(JobError::Spawn {
            kind: ErrorKind::NotFound,
            ..
        }) => return Err(ReadError::Missing),
        Err(JobError::Cancelled) => return Err(ReadError::Failed(CmdError::Cancelled)),
        Err(err) => return Err(ReadError::Unreadable(unreadable(path, &err))),
        Ok(finished) => finished,
    };
    if cancel.is_cancelled() {
        return Err(ReadError::Failed(CmdError::Cancelled));
    }
    match finished.exit.status {
        ExitStatus::Code(0) if !finished.truncated => Ok(finished.stdout),
        ExitStatus::Code(0) => Err(ReadError::Unreadable(CmdError::user(format!(
            "{PROGRAM} said more than {limit} bytes about {}",
            path.display()
        )))),
        _ => {
            let said = String::from_utf8_lossy(&finished.stderr);
            // Its first complaint: the last line is often only `Error exit delayed from previous errors`.
            let said = said.trim().lines().next().unwrap_or("it failed").to_owned();
            Err(ReadError::Unreadable(unreadable(path, &said)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn boxed(bytes: Vec<u8>) -> Box<dyn SeekRead> {
        Box::new(Cursor::new(bytes))
    }

    #[test]
    fn only_the_chosen_directory_accepts_a_resolved_reparse_point() {
        use ned_platform::fs::WinAttributes;

        let folder = Stat {
            kind: FileKind::Dir,
            windows: Some(WinAttributes(
                WinAttributes::DIRECTORY | WinAttributes::REPARSE_POINT,
            )),
            ..Stat::default()
        };
        let path = Path::new("sync");
        assert!(Directory::Chosen(path).check(Ok(folder.clone())).unwrap());
        assert!(Directory::Derived(path).check(Ok(folder)).is_err());
    }

    fn data_of(
        format: Format,
        bytes: Vec<u8>,
        wanted: &[(usize, &str)],
    ) -> io::Result<Vec<(usize, Vec<u8>)>> {
        let mut out = Vec::new();
        Reader::new(format, boxed(bytes), &CancelToken::never())?.each(wanted, &mut |i, data, _| {
            let mut read = Vec::new();
            data.read_to_end(&mut read)?;
            out.push((i, read));
            Ok(true)
        })?;
        Ok(out)
    }

    #[test]
    fn an_oversized_member_cannot_be_published_as_a_prefix() {
        let mut out = Vec::new();
        read_listed(&mut &b"abc"[..], &mut out, 3).expect("exact limit");
        out.clear();
        assert!(read_listed(&mut &b"abcd"[..], &mut out, 3).is_err());
        out.clear();
        assert!(read_listed(&mut &b"abcd"[..], &mut out, u64::MAX).is_err());
        assert!(out.is_empty());
    }

    #[test]
    fn a_staged_tar_must_pass_the_decoder_checksum_after_the_zero_header() {
        use std::io::Write;

        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        encoder.include_checksum(true).unwrap();
        encoder.write_all(&index::tests::tar_of(&[])).unwrap();
        let mut bytes = encoder.finish().unwrap();
        // The empty tar needs no destination. Its checksum follows the end marker.
        let unpack = |bytes| unpack_tar(Format::TarZst, boxed(bytes), Path::new(""), &CancelToken::never());
        unpack(bytes.clone()).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        assert!(unpack(bytes).is_err());
    }

    #[test]
    fn tar_padding_checks_are_bounded_and_cancellable() {
        assert!(index::finish_tar(io::repeat(0)).is_err());
        let cancel = CancelToken::detached();
        cancel.cancel();
        assert!(index::finish_tar(CancelReader(cancel, io::empty())).is_err());
    }

    #[test]
    fn an_archive_rewritten_since_its_listing_is_refused() {
        let before: &[(&str, &[u8])] = &[("a.txt", b"AAAA"), ("b.txt", b"BBBB")];
        let after: &[(&str, &[u8])] = &[("b.txt", b"BBBB"), ("a.txt", b"AAAA")];
        for format in [Format::Zip, Format::Tar] {
            let bytes = match format {
                Format::Zip => index::tests::zip_of(after),
                _ => index::tests::tar_of(after),
            };
            let err = data_of(format, bytes, &[(0, "a.txt")]).unwrap_err();
            assert!(
                err.to_string().contains("changed since it was listed"),
                "{format:?}: {err}"
            );
        }
        let shorter = index::tests::tar_of(&before[..1]);
        let err = data_of(Format::Tar, shorter, &[(1, "b.txt")]).unwrap_err();
        assert!(err.to_string().contains("changed"), "a member gone: {err}");
        let zip = index::tests::zip_of(&before[..1]);
        assert!(
            data_of(Format::Zip, zip, &[(1, "b.txt")]).is_err(),
            "a place gone"
        );
    }

    /// Counts bytes for reads and metadata batches for extraction checks.
    struct Counted(Bytes, std::sync::atomic::AtomicU64);

    impl Vfs for Counted {
        fn read(&self, _p: &Path) -> futures_util::future::BoxFuture<'_, io::Result<Bytes>> {
            panic!("no whole read")
        }

        fn read_at(
            &self,
            _p: &Path,
            offset: u64,
            len: u64,
        ) -> futures_util::future::BoxFuture<'_, io::Result<Bytes>> {
            let start = usize::try_from(offset).unwrap().min(self.0.len());
            let end = (start + usize::try_from(len).unwrap()).min(self.0.len());
            self.1
                .fetch_add((end - start) as u64, std::sync::atomic::Ordering::Relaxed);
            Box::pin(std::future::ready(Ok(self.0.slice(start..end))))
        }

        fn stat(&self, path: &Path) -> futures_util::future::BoxFuture<'_, io::Result<Stat>> {
            assert_eq!(path, Path::new("out"));
            Box::pin(std::future::ready(Ok(Stat {
                kind: FileKind::Dir,
                ..Stat::default()
            })))
        }

        fn lstat_many_checked(
            &self,
            paths: Vec<PathBuf>,
        ) -> futures_util::future::BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let results = paths
                .iter()
                .map(|path| {
                    if path.ends_with("refused") {
                        Err(io::ErrorKind::PermissionDenied.into())
                    } else if path.ends_with("0") {
                        Ok(Stat {
                            kind: FileKind::Symlink,
                            ..Stat::default()
                        })
                    } else {
                        Err(io::ErrorKind::NotFound.into())
                    }
                })
                .collect();
            Box::pin(std::future::ready(Ok(results)))
        }

        fn list_dir(
            &self,
            _p: &Path,
        ) -> futures_util::future::BoxFuture<'_, io::Result<Vec<ned_platform::fs::DirEntry>>> {
            unimplemented!()
        }

        fn save(
            &self,
            _p: &Path,
            _data: Bytes,
            _request: &ned_platform::fs::SaveRequest,
        ) -> futures_util::future::BoxFuture<'_, io::Result<ned_platform::fs::SavedFile>> {
            unimplemented!()
        }
    }

    #[test]
    fn a_dense_destination_takes_sparse_members_over_64_mib_and_their_copies() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::GNUSparse);
        header.set_size(4);
        let hole = 64 << 20;
        let gnu = header.as_gnu_mut().unwrap();
        gnu.set_real_size(hole + 4);
        gnu.sparse[0].set_offset(hole);
        gnu.sparse[0].set_length(4);
        builder.append_data(&mut header, "data", &b"tail"[..]).unwrap();
        let tar = boxed(builder.into_inner().unwrap());
        // The file and seven hard links exceed MEMBER_LIMIT together but share one read.
        let items = (0..8)
            .map(|i| Extract {
                member: Member {
                    size: hole + 4,
                    ..Member::default()
                },
                to: PathBuf::from(i.to_string()),
            })
            .collect();
        let (tx, mut rx) = mpsc::channel(9);
        let vfs = Counted(Bytes::new(), Default::default());
        produce(
            Format::Tar,
            tar,
            &[(0, "data".into(), items)],
            &tx,
            &CancelToken::detached(),
            &vfs,
        );
        let Written::File(path, bytes, _, _) = rx.try_recv().unwrap().unwrap() else {
            panic!("expected a dense file");
        };
        assert_eq!(path, PathBuf::from("0"));
        assert_eq!(bytes.len() as u64, hole + 4);
        assert_eq!(&bytes[bytes.len() - 5..], b"\0tail");
        for i in 1..8 {
            let Written::HardLink(to, first) = rx.try_recv().unwrap().unwrap() else {
                panic!("expected a hard link");
            };
            assert_eq!(first, path);
            assert_eq!(to, PathBuf::from(i.to_string()));
        }
    }

    #[test]
    fn sparse_expansion_stops_between_blocks() {
        let vfs = Counted(Bytes::new(), Default::default());
        let item = Extract {
            member: Member {
                size: 128 << 10,
                ..Member::default()
            },
            to: "original".into(),
        };
        let token = CancelToken::detached();
        struct Stop(CancelToken);
        impl Read for Stop {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                assert!(!self.0.is_cancelled(), "another block read after quit");
                self.0.cancel();
                Ok(out.len())
            }
        }
        let stopped = read_sparse(&vfs, &item, &mut Stop(token.clone()), &token);
        assert!(matches!(stopped, Err(e) if e.kind() == io::ErrorKind::Interrupted));
    }

    #[test]
    fn cancelling_a_paged_reader_prevents_the_next_host_request() {
        let vfs = Arc::new(Counted(
            Bytes::from(vec![1; PART as usize + 1]),
            Default::default(),
        ));
        let cancel = CancelToken::detached();
        let mut parts = Parts {
            vfs: vfs.clone(),
            cancel: cancel.clone(),
            path: PathBuf::from("/ssh:host:/a.tar.gz"),
            len: PART + 1,
            pos: 0,
            part: (0, Bytes::new()),
        };
        parts.read_exact(&mut [0]).unwrap();
        parts.seek(SeekFrom::Start(PART)).unwrap();
        cancel.cancel();
        assert!(parts.read_exact(&mut [0]).is_err());
        assert_eq!(vfs.1.load(std::sync::atomic::Ordering::Relaxed), PART);
    }

    #[test]
    fn a_large_subtree_is_one_nul_separated_list_of_literal_patterns() {
        let item = Extract {
            member: Member {
                raw: Some("./pkg/line\n[*?]".into()),
                ..Member::default()
            },
            to: PathBuf::from("out"),
        };
        let names = member_list(&vec![&item; 100_000]);
        let expected = b"./pkg/line\n\\[\\*\\?]\0";
        assert_eq!(names.len(), 100_000 * expected.len());
        assert!(names.chunks_exact(expected.len()).all(|name| name == expected));
    }

    #[test]
    fn an_archive_is_read_in_the_parts_its_reader_asks_for() {
        // Bytes that do not compress, so the archive is as big as they are.
        let mut x: u32 = 1;
        let big: Vec<u8> = (0..4 << 20)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect();
        let files: &[(&str, &[u8])] = &[("big.bin", &big), ("small.txt", b"small")];
        let bytes = Bytes::from(index::tests::zip_of(files));
        let len = bytes.len() as u64;
        let vfs = Arc::new(Counted(bytes, std::sync::atomic::AtomicU64::new(0)));
        let parts = |vfs: &Arc<Counted>| Parts {
            vfs: Arc::clone(vfs) as Arc<dyn Vfs>,
            cancel: CancelToken::detached(),
            path: PathBuf::from("a.zip"),
            len,
            pos: 0,
            part: (0, Bytes::new()),
        };
        let zone = ned_platform::time::Zone::posix("UTC0").unwrap();
        let members = index::read_zip(parts(&vfs), &zone).unwrap();
        assert_eq!(members.len(), 2);
        let read = vfs.1.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            read <= 2 * PART,
            "the index reads the central directory, not {len} bytes: {read}"
        );
        let mut reader = Reader::new(Format::Zip, Box::new(parts(&vfs)), &CancelToken::never()).unwrap();
        let mut small = Vec::new();
        reader
            .each(&[(1, "small.txt")], &mut |_, data, _| {
                data.read_to_end(&mut small).map(|_| true)
            })
            .unwrap();
        assert_eq!(small, b"small");
        assert!(
            vfs.1.load(std::sync::atomic::Ordering::Relaxed) < len / 2,
            "a member reads its part"
        );
    }
}
