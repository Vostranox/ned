// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The first index command for a project loads its cache on demand.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fmt, io};

use ned_base::LanguageId;
use ned_complete::symbol_index::{Stamp, Symbol, SymbolAt, SymbolSource};
use ned_platform::fs::{Bytes, Vfs};
use rustc_hash::FxHashMap;
use xxhash_rust::xxh3::xxh3_64;

/// How to rebuild the file list on reload or after missed watcher events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileSet {
    Project,
    Command(Arc<str>),
    Paths(Arc<[PathBuf]>),
}

// A replacement, cancellation or forget can release the last copy of an explicit list.
impl Drop for FileSet {
    fn drop(&mut self) {
        if let Self::Paths(paths) = self {
            ned_base::defer_drop(std::mem::take(paths));
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct CachedFile {
    pub(crate) path: Arc<Path>,
    pub(crate) stamp: Stamp,
    /// The index of its language in [`Cache::languages`].
    pub(crate) language: usize,
    pub(crate) symbols: Arc<[Symbol]>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Cache {
    pub(crate) root: PathBuf,
    pub(crate) set: FileSet,
    /// The languages' names, each with the fingerprint of its grammar and tags query when it was saved.
    pub(crate) languages: Vec<(Arc<str>, u64)>,
    pub(crate) files: Vec<CachedFile>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Corrupt(&'static str);

impl fmt::Display for Corrupt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Corrupt {}

pub(crate) fn path_of(dir: &Path, root: &Path) -> PathBuf {
    let name: String = root
        .file_name()
        .map_or_else(|| "root".into(), |name| name.to_string_lossy())
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let hash = xxh3_64(root.as_os_str().as_encoded_bytes());
    dir.join(format!("{name}-{hash:016x}"))
}

/// Both replacement and deletion retire the old file, so lock a stable sibling.
pub(crate) fn lock_path(file: &Path) -> PathBuf {
    let mut sibling = file.as_os_str().to_owned();
    sibling.push(".lock");
    PathBuf::from(sibling)
}

const MAGIC: &[u8; 8] = b"nedindex";

const VERSION: u32 = 1;

/// Magic, version, body length and body xxh3.
const HEADER: usize = MAGIC.len() + 4 + 8 + 8;

/// Limit the input held alongside the decoded index, even if a damaged file has a plausible header.
const MAX_BYTES: u64 = 64 << 20;

const SET_PROJECT: u64 = 0;
const SET_COMMAND: u64 = 1;
const SET_PATHS: u64 = 2;

/// Numbers use LEB128 except for the eight-byte little-endian language fingerprints.
/// Strings and paths start with their UTF-8 byte length. Paths under the root are relative.
struct Writer<'a> {
    out: Vec<u8>,
    root: &'a Path,
}

impl Writer<'_> {
    fn uint(&mut self, mut n: u64) {
        while n >= 0x80 {
            self.out.push((n & 0x7f) as u8 | 0x80);
            n >>= 7;
        }
        self.out.push(n as u8);
    }

    fn count(&mut self, n: usize) {
        self.uint(n as u64);
    }

    fn str(&mut self, s: &str) {
        self.count(s.len());
        self.out.extend_from_slice(s.as_bytes());
    }

    fn path(&mut self, path: &Path) {
        let shown = path.strip_prefix(self.root).unwrap_or(path).to_string_lossy();
        self.str(&shown);
    }

    /// Zero stands for a missing or pre-epoch time, so the seconds count starts at one.
    fn mtime(&mut self, mtime: Option<SystemTime>) {
        match mtime.and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
            Some(since) => {
                self.uint(since.as_secs() + 1);
                self.uint(u64::from(since.subsec_nanos()));
            }
            None => self.uint(0),
        }
    }
}

#[derive(Default)]
struct Strings<'a> {
    numbers: FxHashMap<&'a str, u64>,
    order: Vec<&'a str>,
}

impl<'a> Strings<'a> {
    fn add(&mut self, s: &'a str) {
        if !self.numbers.contains_key(s) {
            self.numbers.insert(s, self.order.len() as u64);
            self.order.push(s);
        }
    }

    fn number(&self, s: &str) -> u64 {
        self.numbers.get(s).copied().unwrap_or_default()
    }
}

/// Skip non-UTF-8 paths in cached files. Explicit lists require UTF-8.
pub(crate) fn encode(cache: &Cache) -> Option<Vec<u8>> {
    let root = cache.root.to_str()?;
    if let FileSet::Paths(paths) = &cache.set
        && paths.iter().any(|path| path.to_str().is_none())
    {
        return None;
    }
    let files: Vec<&CachedFile> = cache.files.iter().filter(|f| f.path.to_str().is_some()).collect();
    let mut strings = Strings::default();
    for symbol in files.iter().flat_map(|f| f.symbols.iter()) {
        strings.add(&symbol.name);
        strings.add(&symbol.kind);
        for part in symbol.container.iter() {
            strings.add(part);
        }
    }
    let mut body = Writer {
        out: Vec::new(),
        root: &cache.root,
    };
    body.str(root);
    match &cache.set {
        FileSet::Project => body.uint(SET_PROJECT),
        FileSet::Command(line) => {
            body.uint(SET_COMMAND);
            body.str(line);
        }
        FileSet::Paths(paths) => {
            body.uint(SET_PATHS);
            body.count(paths.len());
            for path in paths.iter() {
                body.path(path);
            }
        }
    }
    body.count(strings.order.len());
    for s in &strings.order {
        body.str(s);
    }
    body.count(cache.languages.len());
    for (name, fingerprint) in &cache.languages {
        body.str(name);
        body.out.extend_from_slice(&fingerprint.to_le_bytes());
    }
    body.count(files.len());
    for file in files {
        body.path(&file.path);
        body.mtime(file.stamp.mtime);
        body.uint(file.stamp.fingerprint);
        body.count(file.language);
        body.count(file.symbols.len());
        for symbol in file.symbols.iter() {
            body.uint(strings.number(&symbol.name));
            body.uint(strings.number(&symbol.kind));
            body.count(symbol.container.len());
            for part in symbol.container.iter() {
                body.uint(strings.number(part));
            }
            let pos = match &symbol.at {
                SymbolAt::File { pos, .. } | SymbolAt::Buffer { pos, .. } => *pos,
            };
            body.count(pos);
        }
    }
    let body = body.out;
    let mut out = Vec::with_capacity(HEADER + body.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(body.len() as u64).to_le_bytes());
    out.extend_from_slice(&xxh3_64(&body).to_le_bytes());
    out.extend_from_slice(&body);
    Some(out)
}

struct Reader<'a> {
    rest: &'a [u8],
    root: PathBuf,
}

const MALFORMED: Corrupt = Corrupt("malformed");

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Corrupt> {
        let (taken, rest) = self.rest.split_at_checked(n).ok_or(MALFORMED)?;
        self.rest = rest;
        Ok(taken)
    }

    fn uint(&mut self) -> Result<u64, Corrupt> {
        let mut n: u64 = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.take(1)?[0];
            if shift == 63 && byte > 1 {
                return Err(MALFORMED);
            }
            n |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(n);
            }
        }
        Err(MALFORMED)
    }

    /// Each entry needs at least one byte, so the remaining bytes bound the count.
    fn count(&mut self) -> Result<usize, Corrupt> {
        usize::try_from(self.uint()?)
            .ok()
            .filter(|n| *n <= self.rest.len())
            .ok_or(MALFORMED)
    }

    fn index(&mut self) -> Result<usize, Corrupt> {
        usize::try_from(self.uint()?).map_err(|_| MALFORMED)
    }

    fn str(&mut self) -> Result<&'a str, Corrupt> {
        let len = self.count()?;
        std::str::from_utf8(self.take(len)?).map_err(|_| MALFORMED)
    }

    fn path(&mut self) -> Result<PathBuf, Corrupt> {
        let path = Path::new(self.str()?);
        Ok(ned_platform::remote::names::join_reported(&self.root, path))
    }

    fn mtime(&mut self) -> Result<Option<SystemTime>, Corrupt> {
        match self.uint()? {
            0 => Ok(None),
            secs => {
                let nanos = u32::try_from(self.uint()?).map_err(|_| MALFORMED)?;
                if nanos >= 1_000_000_000 {
                    return Err(MALFORMED);
                }
                let since = Duration::new(secs - 1, nanos);
                UNIX_EPOCH.checked_add(since).map(Some).ok_or(MALFORMED)
            }
        }
    }
}

fn checksum(bytes: &[u8], len: u64) -> Result<u64, Corrupt> {
    let header = bytes.get(..HEADER).ok_or(Corrupt("cut short"))?;
    let word = |at: usize| -> u64 {
        let mut le = [0; 8];
        le.copy_from_slice(&header[at..at + 8]);
        u64::from_le_bytes(le)
    };
    if &header[..MAGIC.len()] != MAGIC {
        return Err(Corrupt("not a cache"));
    }
    let mut version = [0; 4];
    version.copy_from_slice(&header[MAGIC.len()..MAGIC.len() + 4]);
    if u32::from_le_bytes(version) != VERSION {
        return Err(Corrupt("of another version"));
    }
    if word(MAGIC.len() + 4).checked_add(HEADER as u64) != Some(len) {
        return Err(Corrupt("cut short"));
    }
    Ok(word(MAGIC.len() + 12))
}

/// Validate the length before reading the body. Bound the second read in case the file grows.
pub(crate) async fn read(vfs: &dyn Vfs, file: &Path, len: u64) -> io::Result<Bytes> {
    if len > MAX_BYTES {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let (header, _) = vfs.read_head(file, HEADER as u64).await?;
    checksum(&header, len).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    vfs.read_max(file, len).await
}

pub(crate) fn decode(bytes: &[u8]) -> Result<Cache, Corrupt> {
    // The file could have been replaced since the header read.
    let expected = checksum(bytes, bytes.len() as u64)?;
    let body = &bytes[HEADER..];
    if expected != xxh3_64(body) {
        return Err(Corrupt("changed"));
    }
    let mut r = Reader {
        rest: body,
        root: PathBuf::new(),
    };
    r.root = PathBuf::from(r.str()?);
    let set = match r.uint()? {
        SET_PROJECT => FileSet::Project,
        SET_COMMAND => FileSet::Command(Arc::from(r.str()?)),
        SET_PATHS => {
            let n = r.count()?;
            let paths = (0..n).map(|_| r.path()).collect::<Result<Vec<_>, _>>()?;
            FileSet::Paths(Arc::from(paths))
        }
        _ => return Err(MALFORMED),
    };
    let n = r.count()?;
    let strings: Vec<Arc<str>> = (0..n).map(|_| r.str().map(Arc::from)).collect::<Result<_, _>>()?;
    let string = |n: usize| strings.get(n).cloned().ok_or(MALFORMED);
    let n = r.count()?;
    let mut languages = Vec::with_capacity(n);
    for _ in 0..n {
        let name = Arc::from(r.str()?);
        let mut le = [0; 8];
        le.copy_from_slice(r.take(8)?);
        languages.push((name, u64::from_le_bytes(le)));
    }
    let none: Arc<[Arc<str>]> = Arc::from([]);
    let mut containers: FxHashMap<Vec<usize>, Arc<[Arc<str>]>> = FxHashMap::default();
    let n = r.count()?;
    let mut files = Vec::with_capacity(n);
    for _ in 0..n {
        let path: Arc<Path> = Arc::from(r.path()?);
        let stamp = Stamp {
            mtime: r.mtime()?,
            fingerprint: r.uint()?,
        };
        let language = r.index()?;
        if language >= languages.len() {
            return Err(MALFORMED);
        }
        let count = r.count()?;
        let mut symbols = Vec::with_capacity(count);
        for _ in 0..count {
            let name = string(r.index()?)?;
            let kind = string(r.index()?)?;
            let parts = r.count()?;
            let container = if parts == 0 {
                Arc::clone(&none)
            } else {
                let numbers = (0..parts).map(|_| r.index()).collect::<Result<Vec<_>, _>>()?;
                match containers.get(&numbers) {
                    Some(shared) => Arc::clone(shared),
                    None => {
                        let names = numbers
                            .iter()
                            .map(|n| string(*n))
                            .collect::<Result<Vec<_>, _>>()?;
                        let shared: Arc<[Arc<str>]> = Arc::from(names);
                        containers.insert(numbers, Arc::clone(&shared));
                        shared
                    }
                }
            };
            symbols.push(Symbol {
                name,
                kind,
                container,
                at: SymbolAt::File {
                    path: Arc::clone(&path),
                    pos: r.index()?,
                },
                source: SymbolSource::Indexed,
            });
        }
        files.push(CachedFile {
            path,
            stamp,
            language,
            symbols: Arc::from(symbols),
        });
    }
    if !r.rest.is_empty() {
        return Err(MALFORMED);
    }
    Ok(Cache {
        root: r.root,
        set,
        languages,
        files,
    })
}

/// A changed grammar or tags query invalidates all cached files for that language.
pub(crate) fn still_current(
    cache: Cache,
    now: impl Fn(&str) -> Option<(LanguageId, u64)>,
) -> Vec<(CachedFile, LanguageId)> {
    let ids: Vec<Option<LanguageId>> = cache
        .languages
        .iter()
        .map(|(name, saved)| {
            now(name)
                .filter(|(_, fingerprint)| fingerprint == saved)
                .map(|(id, _)| id)
        })
        .collect();
    cache
        .files
        .into_iter()
        .filter_map(|file| {
            let id = ids.get(file.language).copied().flatten()?;
            Some((file, id))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ned_platform::fs::Stat;

    use super::*;

    fn symbol(name: &str, kind: &str, container: &[&str], path: &Arc<Path>, pos: usize) -> Symbol {
        Symbol {
            name: Arc::from(name),
            kind: Arc::from(kind),
            container: container.iter().map(|c| Arc::from(*c)).collect(),
            at: SymbolAt::File {
                path: Arc::clone(path),
                pos,
            },
            source: SymbolSource::Indexed,
        }
    }

    fn sample() -> Cache {
        let main: Arc<Path> = Arc::from(Path::new("/proj/src/main.rs"));
        let outside: Arc<Path> = Arc::from(Path::new("/elsewhere/lib.c"));
        let at = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);
        Cache {
            root: PathBuf::from("/proj"),
            set: FileSet::Command(Arc::from("fd -e rs")),
            languages: vec![(Arc::from("rust"), 7), (Arc::from("c"), u64::MAX)],
            files: vec![
                CachedFile {
                    path: Arc::clone(&main),
                    stamp: Stamp {
                        mtime: Some(at),
                        fingerprint: 42,
                    },
                    language: 0,
                    symbols: Arc::from([
                        symbol("main", "function", &[], &main, 3),
                        symbol("run", "method", &["impl App", "mod app"], &main, 300_000),
                        symbol("ünï", "function", &["impl App", "mod app"], &main, 7),
                    ]),
                },
                CachedFile {
                    path: Arc::clone(&outside),
                    stamp: Stamp::of(&Stat::default()),
                    language: 1,
                    symbols: Arc::from([]),
                },
            ],
        }
    }

    #[test]
    fn a_saved_stamp_detects_replacement_and_edits_within_one_tick() {
        let mut cache = sample();
        let mut stat = Stat {
            len: 5,
            mtime: cache.files[0].stamp.mtime,
            id: Some(ned_platform::fs::FileId { dev: 1, ino: 2 }),
            ..Stat::default()
        };
        let mut saved = |stat: &Stat| {
            cache.files[0].stamp = Stamp::of(stat).with_bytes(b"alpha");
            decode(&encode(&cache).unwrap()).unwrap().files[0].stamp
        };
        let first = saved(&stat);
        assert!(Stamp::of(&stat).current(Some(first)));
        stat.id = Some(ned_platform::fs::FileId { dev: 1, ino: 3 });
        assert!(!Stamp::of(&stat).current(Some(first)));

        let reused = saved(&stat);
        stat.entry_time = stat.mtime;
        assert!(!Stamp::of(&stat).current(Some(reused)));
        stat.id = None;
        let created = saved(&stat);
        assert!(!Stamp::of(&stat).current(Some(created)));
        assert_ne!(Stamp::of(&stat).with_bytes(b"bravo"), created);
        stat.entry_time = None;
        assert!(!Stamp::of(&stat).current(Some(created)));

        stat.id = Some(ned_platform::fs::FileId { dev: 1, ino: 3 });
        stat.mtime = Some(UNIX_EPOCH + Duration::from_secs(10));
        stat.entry_time = Some(UNIX_EPOCH + Duration::new(11, 123));
        let precise = saved(&stat);
        assert!(Stamp::of(&stat).current(Some(precise)));
        stat.entry_time = None;
        let coarse = saved(&stat);
        assert!(!Stamp::of(&stat).current(Some(coarse)));
        assert_eq!(Stamp::of(&stat).with_bytes(b"alpha"), coarse);
        assert_ne!(Stamp::of(&stat).with_bytes(b"bravo"), coarse);
    }

    #[test]
    fn a_cut_or_changed_cache_does_not_decode() {
        let bytes = encode(&sample()).unwrap();
        for len in [0, 5, 12, 27, bytes.len() / 2, bytes.len() - 1] {
            assert!(decode(&bytes[..len]).is_err(), "cut at {len}");
        }
        let mut changed = bytes.clone();
        let last = changed.len() - 1;
        changed[last] ^= 1;
        assert!(decode(&changed).is_err(), "a changed byte");
        let mut newer = bytes;
        newer[8] = newer[8].wrapping_add(1);
        assert_eq!(decode(&newer), Err(Corrupt("of another version")));
    }

    #[test]
    #[expect(
        clippy::disallowed_types,
        reason = "the test thread makes a sparse file in its fixture"
    )]
    fn cache_reads_reject_oversized_and_inconsistent_lengths_before_the_body() {
        use std::io::Write;

        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let path = h.path("index");
        let mut header = encode(&sample()).unwrap();
        header.truncate(HEADER);
        let at = MAGIC.len() + 4;
        let len = MAX_BYTES + 1;
        header[at..at + 8].copy_from_slice(&(len - HEADER as u64).to_le_bytes());
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&header).unwrap();
        file.set_len(len).unwrap();
        drop(file);

        h.run("read cache", move |core| async move {
            let vfs = core.services().vfs.as_ref();
            assert_eq!(
                read(vfs, &path, vfs.stat(&path).await.unwrap().len)
                    .await
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::FileTooLarge
            );
            let save = ned_platform::fs::SaveRequest::default();
            header[at..at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
            vfs.save(&path, Bytes::from(header), &save).await.unwrap();
            assert_eq!(
                read(vfs, &path, vfs.stat(&path).await.unwrap().len)
                    .await
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            let bytes = Bytes::from(encode(&sample()).unwrap());
            vfs.save(&path, bytes.clone(), &save).await.unwrap();
            assert_eq!(read(vfs, &path, bytes.len() as u64).await.unwrap(), bytes);
        })
        .unwrap();
    }

    #[test]
    fn cache_integers_and_times_cannot_overflow() {
        let mut bytes = [0xff; 10];
        bytes[9] = 1;
        let read = |bytes: &[u8]| {
            Reader {
                rest: bytes,
                root: PathBuf::new(),
            }
            .uint()
        };
        assert_eq!(read(&bytes), Ok(u64::MAX));
        bytes[9] = 2;
        assert!(read(&bytes).is_err());
        let mut writer = Writer {
            out: Vec::new(),
            root: Path::new(""),
        };
        writer.uint(1);
        writer.uint(1_000_000_000);
        assert!(
            Reader {
                rest: &writer.out,
                root: PathBuf::new()
            }
            .mtime()
            .is_err()
        );
    }

    #[test]
    fn explicit_paths_must_round_trip() {
        let mut cache = sample();
        cache.root = PathBuf::from("/ssh:h:/repo");
        cache.set = FileSet::Paths(Arc::from([PathBuf::from("/ssh:h:/repo/x:notes.rs")]));
        assert_eq!(decode(&encode(&cache).unwrap()).unwrap().set, cache.set);
        cache.set = FileSet::Paths(Arc::from([PathBuf::from(ned_platform::test_tools::not_unicode(
            "a", ".rs",
        ))]));
        assert!(encode(&cache).is_none());
    }
}
