// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The virtual file system. The editor uses [`Vfs`] for local and remote (`ssh`, WSL) file access
//! off the core. The local implementation runs blocking work in the CPU pool's I/O class.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::BoxFuture;
use ned_base::CancelToken;
pub use tokio_util::bytes::Bytes;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FileKind {
    #[default]
    File,
    Dir,
    /// A symbolic link (not followed).
    Symlink,
    /// A device, socket or pipe ([`Stat::special`] says which).
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Special {
    Fifo,
    Socket,
    Char { major: u64, minor: u64 },
    Block { major: u64, minor: u64 },
}

/// The identity of a file across renames and hard links (device and inode on Unix, volume serial and
/// file index on Windows).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
}

/// Creation time guards against inode reuse. Where unavailable, even a status change
/// counts as a different entry. Links are identified without following them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryId {
    kind: FileKind,
    making: Making,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Making {
    Local {
        making: super::local::CreationId,
        changed: Option<SystemTime>,
    },
    /// The host compares the full text. Its device and inode can also identify a listed entry.
    OnHost { text: Arc<str>, id: Option<FileId> },
}

pub const REPLACED: &str = "this is no longer the entry you confirmed";

impl EntryId {
    pub(super) fn local(
        kind: FileKind,
        making: super::local::CreationId,
        changed: Option<SystemTime>,
    ) -> EntryId {
        let changed = changed.filter(|_| making.created.is_none());
        EntryId {
            kind,
            making: Making::Local { making, changed },
        }
    }

    pub(super) fn on_host(text: &str, id: Option<FileId>) -> Option<EntryId> {
        let kind = match text.split_once(' ')?.0 {
            "f" => FileKind::File,
            "d" => FileKind::Dir,
            "l" => FileKind::Symlink,
            _ => FileKind::Other,
        };
        Some(EntryId {
            kind,
            making: Making::OnHost {
                text: text.into(),
                id,
            },
        })
    }

    pub(super) fn host_text(&self) -> Option<&str> {
        match &self.making {
            Making::OnHost { text, .. } => Some(text),
            Making::Local { .. } => None,
        }
    }

    pub fn kind(&self) -> FileKind {
        self.kind
    }

    /// Only the identity that survives a rename or a change to a directory's children.
    pub fn moved_identity(&self) -> (Option<FileId>, Option<SystemTime>) {
        match &self.making {
            Making::Local { making, .. } => (Some(making.id), making.created),
            Making::OnHost { id, .. } => (*id, None),
        }
    }

    /// The id and time comparable with a listing. Host listings supply no entry time.
    pub fn listed_identity(&self) -> (Option<FileId>, Option<SystemTime>) {
        match &self.making {
            Making::Local {
                making,
                changed: Some(time),
            } => (Some(making.id), Some(*time)),
            _ => self.moved_identity(),
        }
    }

    /// A birth stamp survives a rename. The fallback status change time does not.
    pub fn birth_stamp(&self) -> Option<String> {
        match &self.making {
            Making::Local { making, .. } => {
                let stamp = making.created?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
                Some(stamp.as_nanos().to_string())
            }
            Making::OnHost { text, .. } => {
                let stamp = text.splitn(3, ' ').nth(2)?;
                (!stamp.starts_with('c')).then(|| stamp.to_owned())
            }
        }
    }

    pub(crate) fn check(&self, now: &EntryId) -> io::Result<()> {
        if self == now {
            Ok(())
        } else {
            Err(io::Error::other(REPLACED))
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Owner {
    Unix {
        uid: u32,
        gid: u32,
    },
    Sid {
        user: Arc<str>,
        /// Omit the local account domain's `None` group (RID 513).
        group: Option<Arc<str>>,
    },
    #[default]
    Unknown,
}

impl Owner {
    pub fn uid(&self) -> Option<u32> {
        match self {
            Owner::Unix { uid, .. } => Some(*uid),
            Owner::Sid { .. } | Owner::Unknown => None,
        }
    }

    pub fn gid(&self) -> Option<u32> {
        match self {
            Owner::Unix { gid, .. } => Some(*gid),
            Owner::Sid { .. } | Owner::Unknown => None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq)]
pub struct Stat {
    pub kind: FileKind,
    pub len: u64,
    pub mtime: Option<SystemTime>,
    /// Permission bits as POSIX writes them (`0o644`) on every platform. Windows derives `w` from a
    /// regular file's read-only attribute and `x` from its extension when the name is available.
    pub mode: u32,
    pub owner: Owner,
    pub nlink: u64,
    pub id: Option<FileId>,
    /// When a listed entry was created, or its last status change if creation time is unknown.
    /// On Unix, direct and batch lookups of regular files give the status change time.
    /// Only directory entries include this time in equality comparisons.
    pub entry_time: Option<SystemTime>,
    pub special: Option<Special>,
    /// `None` on Unix file systems, including WSL shares.
    pub windows: Option<WinAttributes>,
}

// Publishing a staged file or claiming a name for a move changes Unix ctime.
// The symbol index uses it to detect rewrites, but it is not part of the
// metadata that a save, move or file visit can expect to stay unchanged.
impl PartialEq for Stat {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.len == other.len
            && self.mtime == other.mtime
            && self.mode == other.mode
            && self.owner == other.owner
            && self.nlink == other.nlink
            && self.id == other.id
            && self.special == other.special
            && self.windows == other.windows
    }
}

/// Raw `FILE_ATTRIBUTE_*` bits as returned by `GetFileAttributesW`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WinAttributes(pub u32);

impl WinAttributes {
    pub const READ_ONLY: u32 = 0x1;
    pub const HIDDEN: u32 = 0x2;
    pub const SYSTEM: u32 = 0x4;
    pub const DIRECTORY: u32 = 0x10;
    pub const ARCHIVE: u32 = 0x20;
    pub const REPARSE_POINT: u32 = 0x400;

    pub fn has(self, bits: u32) -> bool {
        self.0 & bits == bits
    }

    /// Reparse points use `l` even for junctions and cloud placeholders reported as regular files.
    pub fn mode_string(self, kind: FileType) -> String {
        let mut mode = String::with_capacity(5);
        mode.push(if self.has(Self::REPARSE_POINT) || kind == FileType::Symlink {
            'l'
        } else if kind == FileType::Dir {
            'd'
        } else {
            '-'
        });
        for (bit, letter) in [
            (Self::ARCHIVE, 'a'),
            (Self::READ_ONLY, 'r'),
            (Self::HIDDEN, 'h'),
            (Self::SYSTEM, 's'),
        ] {
            mode.push(if self.has(bit) { letter } else { '-' });
        }
        mode
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FileType {
    #[default]
    Regular,
    Dir,
    Symlink,
    Fifo,
    Socket,
    Char,
    Block,
    Unknown,
}

impl FileType {
    pub fn letter(self) -> u8 {
        match self {
            FileType::Regular => b'-',
            FileType::Dir => b'd',
            FileType::Symlink => b'l',
            FileType::Fifo => b'p',
            FileType::Socket => b's',
            FileType::Char => b'c',
            FileType::Block => b'b',
            FileType::Unknown => b'?',
        }
    }

    pub fn is_device(self) -> bool {
        matches!(self, FileType::Char | FileType::Block)
    }

    pub fn of(kind: FileKind, special: Option<Special>) -> FileType {
        match (kind, special) {
            (FileKind::File, _) => FileType::Regular,
            (FileKind::Dir, _) => FileType::Dir,
            (FileKind::Symlink, _) => FileType::Symlink,
            (FileKind::Other, Some(Special::Fifo)) => FileType::Fifo,
            (FileKind::Other, Some(Special::Socket)) => FileType::Socket,
            (FileKind::Other, Some(Special::Char { .. })) => FileType::Char,
            (FileKind::Other, Some(Special::Block { .. })) => FileType::Block,
            (FileKind::Other, None) => FileType::Unknown,
        }
    }
}

/// In an execute position, `s` marks set-ID and `t` marks sticky. Uppercase means no execute bit.
pub fn mode_string(kind: FileType, mode: u32) -> String {
    let bit = |mask: u32, c: char| if mode & mask != 0 { c } else { '-' };
    let special = |exec: u32, flag: u32, set: char, unset: char| match (mode & exec != 0, mode & flag != 0) {
        (true, true) => set,
        (false, true) => unset,
        (true, false) => 'x',
        (false, false) => '-',
    };
    let mut s = String::with_capacity(10);
    s.push(char::from(kind.letter()));
    s.push(bit(0o400, 'r'));
    s.push(bit(0o200, 'w'));
    s.push(special(0o100, 0o4000, 's', 'S'));
    s.push(bit(0o040, 'r'));
    s.push(bit(0o020, 'w'));
    s.push(special(0o010, 0o2000, 's', 'S'));
    s.push(bit(0o004, 'r'));
    s.push(bit(0o002, 'w'));
    s.push(special(0o001, 0o1000, 't', 'T'));
    s
}

/// Expects nine permission characters without the type letter.
pub fn parse_permissions(s: &str) -> Option<u32> {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() != 9 {
        return None;
    }
    let mut mode = 0;
    for (class, (special, high)) in [(0o4000, 's'), (0o2000, 's'), (0o1000, 't')]
        .into_iter()
        .enumerate()
    {
        let shift = 6 - 3 * class as u32;
        let (r, w, x) = (chars[3 * class], chars[3 * class + 1], chars[3 * class + 2]);
        mode |= match r {
            'r' => 0o4 << shift,
            '-' => 0,
            _ => return None,
        };
        mode |= match w {
            'w' => 0o2 << shift,
            '-' => 0,
            _ => return None,
        };
        mode |= match x {
            'x' => 0o1 << shift,
            '-' => 0,
            c if c == high => (0o1 << shift) | special,
            c if c == high.to_ascii_uppercase() => special,
            _ => return None,
        };
    }
    Some(mode)
}

impl Stat {
    pub fn file_type(&self) -> FileType {
        FileType::of(self.kind, self.special)
    }

    pub fn mode_string(&self) -> String {
        mode_string(self.file_type(), self.mode)
    }

    /// Whether following this entry could redirect an operation. Windows junctions count too.
    pub fn is_link(&self) -> bool {
        self.kind == FileKind::Symlink || self.windows.is_some_and(|a| a.has(WinAttributes::REPARSE_POINT))
    }

    /// Whole-second timestamps may be rounded and cannot rule out a replacement.
    pub fn tells_apart(&self) -> bool {
        self.id.is_some() || self.has_exact_time()
    }

    pub fn has_exact_time(&self) -> bool {
        let since = self
            .mtime
            .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok());
        since.is_some_and(|since| since.subsec_nanos() != 0)
    }

    /// A directory may have new entries. For files without IDs, also compare contents.
    pub fn moves_as(&self, known: &Stat) -> bool {
        if self.is_link() || known.is_link() || self.kind != known.kind || self.id != known.id {
            return false;
        }
        match self.kind {
            FileKind::Dir => true,
            FileKind::File => (self.len, self.mtime) == (known.len, known.mtime),
            _ => false,
        }
    }

    pub fn is_unchanged(&self, known: &Stat) -> bool {
        let proven = match self.id.zip(known.id) {
            Some((now, then)) => now == then,
            None => self.has_exact_time() && known.has_exact_time(),
        };
        let files = self.kind == FileKind::File && known.kind == FileKind::File;
        files
            && !self.is_link()
            && !known.is_link()
            && proven
            && (self.len, self.mtime) == (known.len, known.mtime)
    }

    /// Compare direct lookups of a file that has not been moved. On Unix
    /// the status time also catches rewrites that restore the original mtime.
    pub fn unchanged_in_place(&self, known: &Stat) -> bool {
        self.is_unchanged(known) && (known.entry_time.is_none() || self.entry_time == known.entry_time)
    }

    /// Staging can take long enough for another save, even to the same inode.
    pub(super) fn check_overwrite(&self, expected: &Stat) -> io::Result<()> {
        if self != expected || self.entry_time != expected.entry_time {
            return Err(io::Error::other("destination changed during staging"));
        }
        Ok(())
    }
}

pub(super) fn changed_meanwhile() -> io::Error {
    io::Error::other("it changed meanwhile")
}

#[derive(Clone, Debug, Eq)]
pub struct DirEntry {
    pub name: OsString,
    /// Its metadata (of the link itself for symlinks).
    pub stat: Stat,
    pub link_target: Option<PathBuf>,
}

impl PartialEq for DirEntry {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.stat == other.stat
            && self.stat.entry_time == other.stat.entry_time
            && self.link_target == other.link_target
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirChildren {
    Empty,
    Only(OsString, FileKind),
    Many,
}

/// Equal-length writes within one file system clock tick can look identical.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Revision {
    pub id: Option<FileId>,
    /// How many names it has, 0 when unknown.
    pub links: u64,
    pub len: u64,
    pub mtime: Option<SystemTime>,
}

impl From<&Stat> for Revision {
    fn from(stat: &Stat) -> Self {
        // Windows' metadata tells the count and the identity together or neither.
        let counted = !cfg!(windows) || stat.id.is_some();
        Self {
            id: stat.id,
            links: if counted { stat.nlink } else { 0 },
            len: stat.len,
            mtime: stat.mtime,
        }
    }
}

impl Revision {
    /// Only compares fields known in both revisions.
    pub fn is_still(&self, now: &Revision) -> bool {
        fn alike<T: PartialEq>(one: Option<T>, other: Option<T>) -> bool {
            one.zip(other).is_none_or(|(one, other)| one == other)
        }
        let links = |revision: &Revision| (revision.links != 0).then_some(revision.links);
        alike(self.id, now.id)
            && alike(links(self), links(now))
            && self.len == now.len
            && alike(self.mtime, now.mtime)
    }

    /// Host scripts expect `DEV:INO`, links, size and `SECONDS.NANOSECONDS`, with `-` for unknowns.
    pub(super) fn words(&self) -> [String; 4] {
        let unknown = || "-".to_owned();
        let since_epoch = |at: SystemTime| at.duration_since(SystemTime::UNIX_EPOCH).ok();
        [
            self.id
                .map_or_else(unknown, |id| format!("{}:{}", id.dev, id.ino)),
            if self.links == 0 {
                unknown()
            } else {
                self.links.to_string()
            },
            self.len.to_string(),
            self.mtime
                .and_then(since_epoch)
                .map_or_else(unknown, |at| format!("{}.{:09}", at.as_secs(), at.subsec_nanos())),
        ]
    }
}

/// Recheck immediately before the first change to avoid overwriting a concurrent write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Expect {
    /// Create exclusively, even if another writer takes the name during the save.
    Absent,
    Present(Revision),
    #[default]
    Any,
}

impl Expect {
    pub fn of(stat: Option<&Stat>) -> Self {
        stat.map_or(Self::Absent, |stat| Self::Present(stat.into()))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct SaveRequest {
    pub expect: Expect,
    /// The expectation describes the directory entry itself. Reject a final symlink,
    /// including a dangling one when creating a file.
    pub no_follow: bool,
    /// For a save over known contents, the xxh3-128 of the bytes the writer read.
    /// Required for [`Expect::Present`] on a remote host when [`Stat::tells_apart`] is false.
    pub expected_hash: Option<u128>,
    /// For a partial read, the number of leading bytes covered by `expected_hash`.
    pub hash_prefix: Option<usize>,
    /// Only applies when no file is expected.
    pub create_parents: bool,
    pub new_file_mode: Option<u32>,
    /// Limit group and other access at creation, subject to the destination host's umask.
    pub new_file_most: Option<u32>,
    /// Local recovery directory. Without one, in-place saves of readable files are refused.
    /// Remote hosts keep their own recovery copies.
    pub copies: Option<PathBuf>,
    /// Allow replacement even if it splits hard links or changes the owner. Reserve for
    /// confirmed overwrites, the editor's own files and patches to a single name.
    /// With `no_follow`, never fall back to overwriting a shared inode in place.
    pub replace_protected: bool,
}

impl SaveRequest {
    /// A new copy starts with ordinary file permissions, narrowed by its source.
    pub(super) fn creation_limit(&self) -> Option<u32> {
        self.new_file_most.map(|mode| 0o666 & (mode | 0o600))
    }

    /// Prefix the old bytes for comparison after a transfer or password prompt.
    /// Returns helper input, prefix length and hash of the new bytes.
    /// `None` means the prior bytes could not be verified. Abort the save.
    pub fn helper_input(&self, data: Bytes, prior: Option<Bytes>) -> Option<(Bytes, Option<usize>, u128)> {
        use xxhash_rust::xxh3::xxh3_128;

        let mut checked = prior.as_deref();
        if let Some(len) = self.hash_prefix {
            checked = Some(checked?.get(..len)?);
        }
        if checked.map(xxh3_128) != self.expected_hash {
            return None;
        }
        let hash = xxh3_128(&data);
        let Some(old) = prior else {
            return Some((data, None, hash));
        };
        let input = [old.as_ref(), data.as_ref()].concat();
        Some((Bytes::from(input), Some(old.len()), hash))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum How {
    Create,
    Replace,
    InPlace,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedFile {
    /// Omit identity and mtime if the metadata might describe another write, forcing a reread.
    pub stat: Stat,
    /// The xxh3-128 of the bytes written: the watcher recognizes ned's own writes by it.
    pub hash: u128,
    pub how: How,
    /// Canonical path, if known and still pointing to the written file.
    pub referent: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the file changed on disk")]
pub struct ChangedOnDisk;

impl From<ChangedOnDisk> for io::Error {
    fn from(err: ChangedOnDisk) -> Self {
        io::Error::other(err)
    }
}

pub fn not_as_expected(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::AlreadyExists
        || err.get_ref().is_some_and(|inner| inner.is::<ChangedOnDisk>())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CopyOpts {
    pub overwrite: bool,
    pub recursive: bool,
    /// Keep modes and times.
    pub preserve: bool,
}

/// A verified prefix is a successful copy, but cannot stand in for the source in a queued delete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Copied {
    pub bytes: u64,
    pub source_grew: bool,
}

impl Copied {
    pub fn complete(bytes: u64) -> Self {
        Self {
            bytes,
            source_grew: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RemoveOpts {
    pub recursive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModeBits {
    Unix,
    /// Only the owner's write bit controls the Windows read-only attribute.
    ReadOnly,
}

/// Capabilities depend on the host holding the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Attributes {
    pub modes: ModeBits,
    pub owners: bool,
    pub system: &'static str,
}

impl Attributes {
    pub const UNIX: Attributes = Attributes {
        modes: ModeBits::Unix,
        owners: true,
        system: "Unix",
    };

    pub const WINDOWS: Attributes = Attributes {
        modes: ModeBits::ReadOnly,
        owners: false,
        system: "Windows",
    };
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnerNames {
    pub users: Vec<(u32, Option<String>)>,
    pub groups: Vec<(u32, Option<String>)>,
}

/// Run I/O off the core and cancel it on future drop where possible.
pub trait Vfs: Send + Sync {
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>>;

    /// `stat` can miss growth or report zero on procfs. Read up to `limit + 1` bytes
    /// to detect overflow. The default buffers the whole file.
    fn read_max(&self, p: &Path, limit: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        let read = self.read(p);
        Box::pin(async move {
            let bytes = read.await?;
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
                return Err(too_large(limit));
            }
            Ok(bytes)
        })
    }

    /// The flag indicates more bytes follow. The default reads the whole file.
    fn read_head(&self, p: &Path, limit: u64) -> BoxFuture<'_, io::Result<(Bytes, bool)>> {
        let read = self.read(p);
        Box::pin(async move {
            let bytes = read.await?;
            let limit = usize::try_from(limit).unwrap_or(usize::MAX);
            Ok(limit_head(bytes, limit))
        })
    }

    /// Short reads indicate EOF. `Unsupported` makes the caller read the whole file.
    fn read_at(&self, _p: &Path, _offset: u64, _len: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        unsupported("reads of a part of a file")
    }

    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>>;

    /// Metadata of the directory entry itself. Only `NotFound` means it is absent.
    fn lstat(&self, _p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        unsupported("link metadata")
    }

    /// Keep results in path order. A dangling link is present. Only `NotFound` confirms absence.
    fn lstat_many_checked(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
        Box::pin(async move {
            let mut stats = Vec::with_capacity(paths.len());
            for batch in paths.chunks(256) {
                stats.extend(futures_util::future::join_all(batch.iter().map(|path| self.lstat(path))).await);
            }
            Ok(stats)
        })
    }

    /// Per-path errors stay in input order. The outer error means no lookup could run.
    fn entry_ids(&self, _paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<EntryId>>>> {
        unsupported("entry identities")
    }

    /// Stats for decisions that change stored state. Only a not-found error confirms absence.
    fn stat_many_checked(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
        Box::pin(async move {
            let mut stats = Vec::with_capacity(paths.len());
            for batch in paths.chunks(256) {
                stats.extend(futures_util::future::join_all(batch.iter().map(|path| self.stat(path))).await);
            }
            Ok(stats)
        })
    }

    /// `None` covers both missing files and failed lookups.
    /// Local lookups share one job so a directory full of links wakes the core only once.
    fn stat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<Stat>>> {
        Box::pin(async move {
            let mut stats = Vec::with_capacity(paths.len());
            for path in &paths {
                stats.push(self.stat(path).await.ok());
            }
            stats
        })
    }

    /// The default follows links, so dangling links appear missing. Override for link metadata.
    fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
        Box::pin(async move {
            let mut entries = Vec::with_capacity(paths.len());
            for path in &paths {
                entries.push(self.stat(path).await.ok().map(|stat| DirEntry {
                    name: path.file_name().map(OsString::from).unwrap_or_default(),
                    stat,
                    link_target: None,
                }));
            }
            entries
        })
    }

    /// The default assumes write access and lets the save report any failure.
    fn writable(&self, p: &Path) -> BoxFuture<'_, io::Result<bool>> {
        let _ = p;
        Box::pin(std::future::ready(Ok(true)))
    }

    /// Resolve links and preserve on-disk case and Unicode form for path comparisons.
    /// HFS+ stores names in NFD. APFS preserves the form it was given.
    /// Windows uses `C:/…` or `//server/share/…` and keeps other verbatim prefixes.
    /// `Unsupported` means the file system has no canonical names.
    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        let _ = p;
        unsupported("canonicalize")
    }

    /// Bytes available to an unprivileged user.
    fn free_space(&self, dir: &Path) -> BoxFuture<'_, io::Result<u64>> {
        let _ = dir;
        unsupported("free_space")
    }

    /// Exclude `.` and `..` so an empty directory has no entries.
    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>>;

    /// Completion needs names, kinds, modes, sizes and modification times only.
    fn list_for_completion(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.list_dir(p)
    }

    fn dir_children(&self, dir: &Path) -> BoxFuture<'_, io::Result<DirChildren>> {
        let listed = self.list_dir(dir);
        Box::pin(async move {
            let entries = listed.await?;
            match entries.as_slice() {
                [] => Ok(DirChildren::Empty),
                [only] => Ok(DirChildren::Only(only.name.clone(), only.stat.kind)),
                _ => {
                    ned_base::defer_drop(entries);
                    Ok(DirChildren::Many)
                }
            }
        })
    }

    /// Follow links at save time and verify that `name` still names the file written.
    /// On mismatch, change nothing and return an error that [`not_as_expected`] recognizes.
    /// Recheck the expected revision immediately before mutation. Unless replacement is
    /// forced, back up and write in place to preserve hard links and metadata.
    /// A file with one name can be replaced outright if its owner, mode and attributes survive.
    /// Directory sync failure after publication does not fail the save.
    fn save(&self, name: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>>;

    fn rename(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        let _ = (from, to);
        unsupported("rename")
    }

    /// Moves an entry to a free name. On Unix drives without exclusive renames or hard links,
    /// another writer can take the name between the final check and the rename.
    fn move_new(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        let _ = (from, to);
        unsupported("exclusive move")
    }

    /// Install a private entry at a free name, preserving read-only directory
    /// modes. Never fall back to a check followed by an overwriting rename.
    fn publish_staged(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        let _ = (from, to);
        unsupported("exclusive publication")
    }

    /// Only for private trees whose directory modes can be relaxed during cleanup.
    fn remove_stage(&self, dir: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.remove(dir, RemoveOpts { recursive: true })
    }

    /// Create missing parents for directories. Refuse links anywhere along the path.
    fn create_direct(&self, path: &Path, kind: FileKind) -> BoxFuture<'_, io::Result<()>> {
        let _ = (path, kind);
        unsupported("creation without following links")
    }

    /// Makes the destination folder, then renames the file or directory in one exclusive step.
    /// Refuses links along either path, changes to the source ([`Stat::moves_as`]) and copies.
    fn rename_known(&self, from: &Path, to: &Path, known: &Stat) -> BoxFuture<'_, io::Result<()>> {
        let _ = (from, to, known);
        unsupported("rename of a known entry")
    }

    fn can_rename_known(&self, path: &Path) -> BoxFuture<'_, io::Result<()>> {
        let _ = path;
        Box::pin(std::future::ready(Ok(())))
    }

    /// Cross-device moves may cancel during copying. Once published, finish the move.
    /// Return the staged copy's identity if the move assigned a new one.
    fn move_cancellable(
        &self,
        from: &Path,
        to: &Path,
        overwrite: bool,
        cancel: CancelToken,
    ) -> BoxFuture<'_, io::Result<Option<EntryId>>> {
        if let Err(err) = super::ops::check_cancel(&cancel) {
            return Box::pin(std::future::ready(Err(err)));
        }
        let moved = if overwrite {
            self.rename(from, to)
        } else {
            self.move_new(from, to)
        };
        Box::pin(async move { moved.await.map(|()| None) })
    }

    /// A failed directory sync is an error since this file may be a backup.
    fn write_exclusive(&self, path: &Path, data: Bytes, mode: Option<u32>) -> BoxFuture<'_, io::Result<()>> {
        let _ = (path, data, mode);
        unsupported("exclusive write")
    }

    /// Writes and syncs a new temporary file. Its name need not survive a crash.
    fn stage_file(&self, path: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        self.write_exclusive(path, data, Some(mode))
    }

    /// Syncs the folder of a published file before removing or replacing its source.
    fn sync_parent(&self, _path: &Path) -> BoxFuture<'_, io::Result<()>> {
        unsupported("directory sync")
    }

    fn copy(&self, from: &Path, to: &Path, o: CopyOpts) -> BoxFuture<'_, io::Result<u64>> {
        let _ = (from, to, o);
        unsupported("copy")
    }

    fn remove(&self, p: &Path, o: RemoveOpts) -> BoxFuture<'_, io::Result<()>> {
        let _ = (p, o);
        unsupported("remove")
    }

    /// Unlinks a regular file or symlink. A replacement directory stays in place.
    fn remove_file(&self, _p: &Path) -> BoxFuture<'_, io::Result<()>> {
        unsupported("unlink file")
    }

    /// Verify [`Stat::is_unchanged`] at the point of removal. Local Unix
    /// callers should pass the status time from a fresh direct lookup.
    fn remove_known(&self, p: &Path, known: &Stat) -> BoxFuture<'_, io::Result<()>> {
        let _ = (p, known);
        unsupported("removal of a known file")
    }

    /// If a file replaces the directory, leave it untouched.
    fn remove_empty_dir(&self, _p: &Path) -> BoxFuture<'_, io::Result<()>> {
        unsupported("remove empty directory")
    }

    /// Cancellation resolves only after the worker stops changing the destination.
    fn copy_cancellable(
        &self,
        from: &Path,
        to: &Path,
        o: CopyOpts,
        cancel: CancelToken,
    ) -> BoxFuture<'_, io::Result<Copied>> {
        if let Err(err) = super::ops::check_cancel(&cancel) {
            return Box::pin(std::future::ready(Err(err)));
        }
        let copying = self.copy(from, to, o);
        Box::pin(async move { copying.await.map(Copied::complete) })
    }

    /// Check for replacement immediately before removal. Another entry can still take the
    /// name between system calls. Cancellation takes effect between removals.
    fn remove_entry(&self, p: &Path, entry: &EntryId, cancel: CancelToken) -> BoxFuture<'_, io::Result<()>> {
        let _ = (p, entry, cancel);
        unsupported("removal of a known entry")
    }

    /// Previews and emptiness checks need only names, so backends can skip metadata lookups.
    fn entry_count(&self, dir: &Path, at_most: usize) -> BoxFuture<'_, io::Result<usize>> {
        let listed = self.list_dir(dir);
        Box::pin(async move {
            let entries = listed.await?;
            let count = entries.len().min(at_most);
            ned_base::defer_drop(entries);
            Ok(count)
        })
    }

    /// Reads block. Use on the CPU pool, never on the core.
    /// On `Unsupported`, archive readers fall back to [`Vfs::read_at`], then a whole-file read.
    fn open_reader(&self, p: &Path) -> BoxFuture<'_, io::Result<Box<dyn SeekRead>>> {
        let _ = p;
        unsupported("open_reader")
    }

    fn stage_sparse(&self, _path: &Path, _mode: u32) -> BoxFuture<'_, io::Result<super::atomic::SparseFile>> {
        unsupported("sparse writes")
    }

    /// Local extraction can skip syncing, but must still refuse to overwrite an existing entry.
    fn write_exclusive_buffered(&self, path: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        self.write_exclusive(path, data, Some(mode & 0o777 & !crate::umask()))
    }

    /// May replace an existing file. Local extraction skips syncing because it can be repeated.
    /// Strip set-ID and sticky bits from archive modes before applying the umask.
    fn write_new(&self, p: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        let request = SaveRequest {
            create_parents: true,
            new_file_mode: Some(mode & 0o777 & !crate::umask()),
            ..SaveRequest::default()
        };
        let save = self.save(p, data, &request);
        Box::pin(async move { save.await.map(drop) })
    }

    /// Creates an empty file exclusively, returning AlreadyExists if its name is taken.
    fn create_file(&self, _p: &Path) -> BoxFuture<'_, io::Result<()>> {
        unsupported("create_file")
    }

    fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let _ = p;
        unsupported("create_dir_all")
    }

    fn set_permissions(&self, p: &Path, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        let _ = (p, mode);
        unsupported("set_permissions")
    }

    /// Resolve on the host in request order. Outer `None` requests local lookup.
    fn owner_names(&self, dir: &Path, uids: Vec<u32>, gids: Vec<u32>) -> BoxFuture<'_, Option<OwnerNames>> {
        let _ = (dir, uids, gids);
        Box::pin(std::future::ready(None))
    }

    fn attributes(&self, p: &Path) -> Attributes {
        let _ = p;
        Attributes::UNIX
    }

    fn symlink(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        let _ = (target, link);
        unsupported("symlink")
    }

    /// Replaces a file or empty directory with a symbolic link after overwrite was confirmed.
    fn replace_symlink(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (target, link) = (target.to_owned(), link.to_owned());
        Box::pin(async move {
            let dir = super::atomic::parent_of(&link)?;
            let before = super::if_present(self.lstat(&link).await)?;
            let staged = super::atomic::temp_path(&dir, Path::new("link"))?;
            self.symlink(&target, &staged).await?;
            let result = async {
                let Some(before) = before else {
                    return self.move_new(&staged, &link).await;
                };
                self.lstat(&link).await?.check_overwrite(&before)?;
                if before.kind != FileKind::Dir {
                    return self.rename(&staged, &link).await;
                }
                if self.entry_count(&link, 1).await? != 0 {
                    return Err(io::ErrorKind::DirectoryNotEmpty.into());
                }
                let backup = super::atomic::temp_path(&dir, Path::new("previous-link-destination"))?;
                self.move_new(&link, &backup).await?;
                if let Err(err) = self.move_new(&staged, &link).await {
                    if let Err(restore) = self.move_new(&backup, &link).await {
                        return Err(io::Error::new(
                            err.kind(),
                            format!(
                                "{err}. The original is at {} because restoring it failed: {restore}",
                                backup.display()
                            ),
                        ));
                    }
                    return Err(err);
                }
                self.remove_empty_dir(&backup).await
            }
            .await;
            match result {
                Err(err) => match super::if_present(self.remove_file(&staged).await) {
                    Err(left) => Err(super::ops::left_behind(&err, &staged, &left)),
                    Ok(_) => Err(err),
                },
                done => done,
            }
        })
    }

    /// Creates a junction to an absolute local directory, optionally replacing a confirmed conflict.
    fn junction(&self, target: &Path, link: &Path, overwrite: bool) -> BoxFuture<'_, io::Result<()>> {
        let _ = (target, link, overwrite);
        unsupported("junction")
    }

    fn hard_link(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        let _ = (target, link);
        unsupported("hard_link")
    }

    fn trash(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_owned();
        Box::pin(async move {
            let mut found = self.entry_ids(vec![path.clone()]).await?;
            let entry = found.pop().ok_or(io::ErrorKind::NotFound)??;
            self.trash_entry(&path, &entry).await
        })
    }

    /// Check for replacement as in [`Vfs::remove_entry`].
    fn trash_entry(&self, p: &Path, entry: &EntryId) -> BoxFuture<'_, io::Result<()>> {
        let _ = (p, entry);
        unsupported("trash")
    }
}

pub async fn remove_if_present<F: Vfs + ?Sized>(vfs: &F, path: &Path) -> io::Result<()> {
    match vfs.remove(path, RemoveOpts::default()).await {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub trait SeekRead: io::Read + io::Seek + Send {}

impl<T: io::Read + io::Seek + Send> SeekRead for T {}

pub(super) fn limit_head(bytes: Bytes, limit: usize) -> (Bytes, bool) {
    if bytes.len() > limit {
        (bytes.slice(..limit), true)
    } else {
        (bytes, false)
    }
}

pub(crate) fn too_large(limit: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::FileTooLarge,
        format!("the file holds more than {limit} bytes"),
    )
}

fn unsupported<'a, T: Send + 'a>(what: &'static str) -> BoxFuture<'a, io::Result<T>> {
    Box::pin(std::future::ready(Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("this file system does not support {what}"),
    ))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_time_distinguishes_listings_but_allows_a_rename() {
        let before = DirEntry {
            name: "file".into(),
            stat: Stat::default(),
            link_target: None,
        };
        let mut after = before.clone();
        after.stat.entry_time = Some(SystemTime::UNIX_EPOCH);
        assert_eq!(before.stat, after.stat);
        assert_ne!(before, after);
        after.stat.mode = 0o600;
        assert_ne!(before.stat, after.stat);
    }

    #[test]
    fn only_an_identity_or_an_exact_time_proves_a_file() {
        let file = |ino: Option<u64>, nanos| Stat {
            len: 5,
            id: ino.map(|ino| FileId { dev: 1, ino }),
            mtime: Some(SystemTime::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, nanos)),
            ..Stat::default()
        };
        let (known, exact, coarse) = (file(Some(1), 0), file(None, 700), file(None, 0));
        assert!(known.tells_apart() && exact.tells_apart() && !coarse.tells_apart());
        assert!(known.is_unchanged(&known) && exact.is_unchanged(&exact));
        assert!(
            !coarse.is_unchanged(&coarse),
            "another file can have the same size and time"
        );
        assert!(!file(Some(2), 0).is_unchanged(&known));
        assert!(
            !coarse.is_unchanged(&known),
            "one look without an identity proves nothing"
        );
        assert!(exact.is_unchanged(&file(Some(1), 700)));
        let other = Stat {
            len: 6,
            ..known.clone()
        };
        assert!(!other.is_unchanged(&known) && !other.moves_as(&known));
        assert!(!file(Some(2), 0).moves_as(&known));
        let directory = |ino| Stat {
            kind: FileKind::Dir,
            ..file(ino, 0)
        };
        assert!(directory(Some(1)).moves_as(&directory(Some(1))));
        assert!(!directory(Some(2)).moves_as(&directory(Some(1))));
        assert!(
            !directory(Some(1)).moves_as(&known) && !directory(Some(1)).is_unchanged(&directory(Some(1)))
        );
        let link = Stat {
            kind: FileKind::Symlink,
            ..known
        };
        assert!(!link.moves_as(&link) && !link.is_unchanged(&link));
    }
}
