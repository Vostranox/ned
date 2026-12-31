// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Archive indexes include directories implied by member paths. Reject `..` components
//! so extraction cannot climb out of its destination.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};

use ned_platform::fs::FileType;
use ned_platform::time::{Zone, days_from_civil};
use rustc_hash::FxHashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Zip,
    Tar,
    TarGz,
    TarZst,
    Program,
}

/// Archive suffixes in lower case, longest first where one suffix ends in another.
const ENDINGS: [(&str, Format); 18] = [
    (".tar.gz", Format::TarGz),
    (".tgz", Format::TarGz),
    (".tar.zst", Format::TarZst),
    (".tzst", Format::TarZst),
    (".tar.xz", Format::Program),
    (".txz", Format::Program),
    (".tar.bz2", Format::Program),
    (".tbz2", Format::Program),
    (".tbz", Format::Program),
    (".tar", Format::Tar),
    (".zip", Format::Zip),
    (".jar", Format::Zip),
    (".war", Format::Zip),
    (".ear", Format::Zip),
    (".xpi", Format::Zip),
    (".7z", Format::Program),
    (".rar", Format::Program),
    (".cbr", Format::Program),
];

impl Format {
    pub fn of(path: &Path) -> Option<Format> {
        let name = path.file_name()?.to_str()?.to_ascii_lowercase();
        ENDINGS
            .iter()
            .find(|(ending, _)| name.len() > ending.len() && name.ends_with(ending))
            .map(|&(_, format)| format)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Member {
    /// Its path in the archive: relative, `/`-separated, without a trailing `/`.
    pub path: String,
    /// Hard links appear as regular files.
    pub kind: FileType,
    pub size: u64,
    pub mode: u32,
    /// Its last modification, in seconds since the epoch.
    pub mtime: i64,
    pub owner: Option<String>,
    pub group: Option<String>,
    pub uid: u32,
    pub gid: u32,
    pub link: Option<String>,
    /// Tar stores the bytes once. A hard link names that member from the archive root.
    pub hard_link: Option<String>,
    /// Its name as `bsdtar` lists it (`./a/x.txt`), which `bsdtar` reads it by.
    pub raw: Option<String>,
    /// Zip index or tar header number. Implicit directories have none.
    pub ordinal: Option<usize>,
}

pub(crate) fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

impl Member {
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    pub fn parent(&self) -> &str {
        parent_of(&self.path)
    }

    pub fn is_dir(&self) -> bool {
        self.kind == FileType::Dir
    }
}

#[derive(Clone, Debug, Default)]
pub struct Index {
    pub members: Vec<Member>,
    /// Indices into `members`, keyed by directory (`""` for the root).
    children: FxHashMap<String, Vec<usize>>,
    by_path: FxHashMap<String, usize>,
    /// A keep-existing extractor would select the first entry instead.
    pub(super) repeated_paths: bool,
    /// Tar keys escape non-UTF-8 bytes and literal backslashes. Keep the original
    /// components for extraction, including those of implied directories.
    native: FxHashMap<String, OsString>,
}

impl Index {
    /// The last entry wins for duplicate paths, as in an appended tar.
    /// Implicit directories take their newest member's date.
    pub fn new(members: Vec<Member>) -> Index {
        let mut index = Index::default();
        for member in members {
            index.add(member);
        }
        index.make_up_dirs();
        for i in 0..index.members.len() {
            let size = match index.data_of(&index.members[i]) {
                Ok(target) if index.members[i].hard_link.is_some() => target.size,
                _ => continue,
            };
            index.members[i].size = size;
        }
        index
    }

    fn add(&mut self, member: Member) {
        match self.by_path.get(&member.path) {
            Some(&at) => {
                self.repeated_paths = true;
                self.members[at] = member;
            }
            None => {
                self.by_path.insert(member.path.clone(), self.members.len());
                self.members.push(member);
            }
        }
    }

    fn make_up_dirs(&mut self) {
        let mut made: Vec<Member> = Vec::new();
        for i in 0..self.members.len() {
            let mut dir = self.members[i].parent().to_owned();
            let mtime = self.members[i].mtime;
            while !dir.is_empty() {
                match self.by_path.get(&dir) {
                    Some(&at) if at < self.members.len() => break,
                    Some(&at) => {
                        let m = &mut made[at - self.members.len()];
                        m.mtime = m.mtime.max(mtime);
                    }
                    None => {
                        self.by_path.insert(dir.clone(), self.members.len() + made.len());
                        made.push(Member {
                            path: dir.clone(),
                            kind: FileType::Dir,
                            mode: 0o755,
                            mtime,
                            ..Member::default()
                        });
                    }
                }
                dir = parent_of(&dir).to_owned();
            }
        }
        self.members.extend(made);
        for (i, member) in self.members.iter().enumerate() {
            self.children
                .entry(member.parent().to_owned())
                .or_default()
                .push(i);
        }
    }

    pub fn children<'a>(&'a self, dir: &str) -> impl Iterator<Item = &'a Member> + use<'a> {
        self.children
            .get(dir)
            .into_iter()
            .flatten()
            .map(|&i| &self.members[i])
    }

    pub fn get(&self, path: &str) -> Option<&Member> {
        self.by_path.get(path).map(|&i| &self.members[i])
    }

    pub(super) fn native_name<'a>(&'a self, key: &'a str) -> &'a OsStr {
        self.native
            .get(key)
            .map_or_else(|| OsStr::new(key), OsString::as_os_str)
    }

    pub(super) fn relative_path(&self, key: &str) -> PathBuf {
        key.split('/').map(|part| self.native_name(part)).collect()
    }

    pub fn has_dir(&self, dir: &str) -> bool {
        dir.is_empty() || self.get(dir).is_some_and(Member::is_dir)
    }

    /// Parents precede children, including those below symlinks that extraction must reject.
    pub fn subtree(&self, path: &str) -> Vec<&Member> {
        let mut out = Vec::new();
        let mut todo: Vec<&Member> = self.get(path).into_iter().collect();
        while let Some(member) = todo.pop() {
            out.push(member);
            todo.extend(self.children(&member.path));
        }
        out
    }

    /// Follows hard links to the member holding the bytes.
    pub fn data_of<'a>(&'a self, member: &'a Member) -> Result<&'a Member, String> {
        let mut at = member;
        for _ in 0..MAX_HARD_LINKS {
            let Some(target) = &at.hard_link else {
                return Ok(at);
            };
            at = self.get(target).filter(|t| !t.is_dir()).ok_or_else(|| {
                format!(
                    "{} is a hard link to {target}, which the archive does not hold",
                    member.path
                )
            })?;
        }
        Err(format!("{} is a hard link in a loop", member.path))
    }

    pub fn link_above<'a>(&'a self, path: &'a str) -> Option<&'a str> {
        path.match_indices('/')
            .map(|(at, _)| &path[..at])
            .find(|dir| self.get(dir).is_some_and(|m| m.kind == FileType::Symlink))
    }

    pub fn len(&self) -> usize {
        self.members.len()
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }
}

const MAX_HARD_LINKS: usize = 8;

pub fn plain_path(name: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in Path::new(name).components() {
        match part {
            Component::Normal(p) => parts.push(p.to_str()?),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            Component::ParentDir => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

pub fn local_seconds(zone: &Zone, (y, m, d): (i64, i64, i64), (h, min, s): (i64, i64, i64)) -> i64 {
    let local = days_from_civil(y, m, d) * 86_400 + h * 3600 + min * 60 + s;
    let guess = local - i64::from(zone.offset_at(local));
    local - i64::from(zone.offset_at(guess))
}

/// DOS timestamps are local. Prefer the extended timestamp when present.
pub fn read_zip<R: Read + Seek>(r: R, zone: &Zone) -> io::Result<Vec<Member>> {
    let mut archive = zip::ZipArchive::new(r).map_err(io::Error::other)?;
    let mut members = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let (mut member, symlink) = {
            let file = archive.by_index_raw(i).map_err(io::Error::other)?;
            let Some(path) = file.name().ok().as_deref().and_then(plain_path) else {
                continue;
            };
            let kind = if file.is_dir() {
                FileType::Dir
            } else if file.is_symlink() {
                FileType::Symlink
            } else {
                FileType::Regular
            };
            let mode = file
                .unix_mode()
                .map_or(if kind == FileType::Dir { 0o755 } else { 0o644 }, |m| m & 0o7777);
            let stamped = file.extra_data_fields().find_map(|field| match field {
                zip::extra_fields::ExtraField::ExtendedTimestamp(ts) => ts.mod_time(),
                _ => None,
            });
            let mtime = stamped.map(i64::from).or_else(|| {
                file.last_modified().map(|t| {
                    let date = (i64::from(t.year()), i64::from(t.month()), i64::from(t.day()));
                    let time = (i64::from(t.hour()), i64::from(t.minute()), i64::from(t.second()));
                    local_seconds(zone, date, time)
                })
            });
            let member = Member {
                path,
                kind,
                size: if kind == FileType::Dir { 0 } else { file.size() },
                mode,
                mtime: mtime.unwrap_or(0),
                ordinal: Some(i),
                ..Member::default()
            };
            (member, kind == FileType::Symlink)
        };
        if symlink {
            member.link = link_target(&mut archive, i);
        }
        members.push(member);
    }
    Ok(members)
}

const LINK_TARGET_LIMIT: u64 = 4096;

/// A zip stores the target as file data, which may be encrypted.
fn link_target<R: Read + Seek>(archive: &mut zip::ZipArchive<R>, i: usize) -> Option<String> {
    let mut target = Vec::new();
    archive
        .by_index(i)
        .ok()?
        .take(LINK_TARGET_LIMIT)
        .read_to_end(&mut target)
        .ok()?;
    Some(String::from_utf8_lossy(&target).into_owned())
}

pub(super) fn tar_key(path: &Path) -> Option<String> {
    if path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    let key = crate::listing::key_of_rel(path);
    (!key.is_empty()).then_some(key)
}

/// Skip devices, FIFOs and global pax headers in both the index and the
/// bundled extractor. The reader handles per-entry headers.
pub(super) fn tar_kind(kind: tar::EntryType) -> Option<FileType> {
    match kind {
        t if t.is_dir() => Some(FileType::Dir),
        t if t.is_symlink() => Some(FileType::Symlink),
        t if t.is_file() || t.is_hard_link() || t.is_contiguous() || t.is_gnu_sparse() => {
            Some(FileType::Regular)
        }
        _ => None,
    }
}

fn tar_members<R: Read>(entries: tar::Entries<'_, R>) -> io::Result<Index> {
    let mut members = Vec::new();
    let mut native = FxHashMap::default();
    for (i, entry) in entries.enumerate() {
        let entry = entry?;
        let header = entry.header();
        let Some(kind) = tar_kind(header.entry_type()) else {
            continue;
        };
        let name = entry.path()?;
        let Some(path) = tar_key(&name) else {
            continue;
        };
        if path.contains('\\') {
            for part in name.iter() {
                if let std::borrow::Cow::Owned(key) = crate::listing::key_of(part) {
                    native.insert(key, part.to_owned());
                }
            }
        }
        let target = entry.link_name()?;
        let (link, hard_link) = match kind {
            FileType::Symlink => {
                let link = target.map(|target| {
                    let key = crate::listing::key_of(target.as_os_str());
                    if let std::borrow::Cow::Owned(key) = &key {
                        native.insert(key.clone(), target.as_os_str().to_owned());
                    }
                    key.into_owned()
                });
                (link, None)
            }
            _ if header.entry_type().is_hard_link() => (None, target.as_deref().and_then(tar_key)),
            _ => (None, None),
        };
        let name = |n: Result<Option<&str>, _>| n.ok().flatten().filter(|n| !n.is_empty()).map(str::to_owned);
        members.push(Member {
            path,
            kind,
            size: if kind == FileType::Regular {
                entry.size()
            } else {
                0
            },
            mode: header.mode().unwrap_or(0o644) & 0o7777,
            mtime: header.mtime().map_or(0, |t| i64::try_from(t).unwrap_or(i64::MAX)),
            owner: name(header.username()),
            group: name(header.groupname()),
            uid: header
                .uid()
                .ok()
                .and_then(|id| u32::try_from(id).ok())
                .unwrap_or(0),
            gid: header
                .gid()
                .ok()
                .and_then(|id| u32::try_from(id).ok())
                .unwrap_or(0),
            link,
            hard_link,
            raw: None,
            ordinal: Some(i),
        });
    }
    let mut index = Index::new(members);
    index.native = native;
    Ok(index)
}

pub fn read_tar<R: Read + Seek>(r: R) -> io::Result<Index> {
    tar_members(tar::Archive::new(r).entries_with_seek()?)
}

pub fn read_tar_stream<R: Read>(r: R) -> io::Result<Index> {
    tar_members(tar::Archive::new(r).entries()?)
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `bsdtar -tv` needs matching names from `-tf` to disambiguate some hard links.
pub fn parse_listing(out: &str, zone: &Zone, now: i64, names: Option<&str>) -> Option<Vec<Member>> {
    let mut members = Vec::new();
    let mut names = names.map(str::lines);
    for (i, line) in out.lines().enumerate() {
        let raw = names.as_mut().and_then(Iterator::next);
        // The delimiter can occur in either operand. Validate the boundary against the
        // independent list of names before stripping the listing's escapes.
        let boundary = if line.starts_with('h') && line.find(" link to ") != line.rfind(" link to ") {
            let (_, end) = fields(line)?;
            let raw = raw?;
            line.get(end + 1..)?
                .strip_prefix(raw)?
                .strip_prefix(" link to ")?;
            Some(raw.replace(r"\\", "\\").len())
        } else {
            None
        };
        if let Some(m) = parse_line(line, zone, now, boundary) {
            members.push(Member {
                ordinal: Some(i),
                ..m
            });
        }
    }
    Some(members)
}

fn fields(line: &str) -> Option<([&str; 8], usize)> {
    let mut out = [""; 8];
    let mut rest = 0;
    for slot in &mut out {
        let start = rest + line[rest..].find(|c: char| c != ' ')?;
        let end = line[start..].find(' ').map_or(line.len(), |n| start + n);
        *slot = &line[start..end];
        rest = end;
    }
    Some((out, rest))
}

fn parse_line(line: &str, zone: &Zone, now: i64, boundary: Option<usize>) -> Option<Member> {
    let ([mode, _links, owner, group, size, month, day, when], end) = fields(line)?;
    let name = line.get(end + 1..)?;
    // bsdtar doubles literal backslashes when printing names and link targets.
    let unescaped = name.contains(r"\\").then(|| name.replace(r"\\", "\\"));
    let name = unescaped.as_deref().unwrap_or(name);
    let kind = match mode.as_bytes().first()? {
        b'd' => FileType::Dir,
        b'l' => FileType::Symlink,
        b'-' | b'h' => FileType::Regular,
        _ => return None,
    };
    let (name, link, hard_link) = match kind {
        FileType::Symlink => name
            .split_once(" -> ")
            .map_or((name, None, None), |(n, t)| (n, Some(t.to_owned()), None)),
        _ if mode.starts_with('h') => {
            let split = if let Some(at) = boundary {
                let (n, rest) = name.split_at_checked(at)?;
                Some((n, rest.strip_prefix(" link to ")?))
            } else {
                name.split_once(" link to ")
            };
            split.map_or((name, None, None), |(n, t)| (n, None, plain_path(t)))
        }
        _ => (name, None, None),
    };
    let month = MONTHS.iter().position(|m| *m == month)? as i64 + 1;
    let day: i64 = day.parse().ok()?;
    let mtime = match when.split_once(':') {
        Some((h, m)) => {
            let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
            let (year, _, _) = ned_platform::time::civil_from_days(
                (now + i64::from(zone.offset_at(now))).div_euclid(86_400),
            );
            // `bsdtar` omits the year within six months of now. Allow a day of clock skew.
            let this_year = local_seconds(zone, (year, month, day), (h, m, 0));
            if this_year > now + 86_400 {
                local_seconds(zone, (year - 1, month, day), (h, m, 0))
            } else {
                this_year
            }
        }
        None => local_seconds(zone, (when.parse().ok()?, month, day), (0, 0, 0)),
    };
    Some(Member {
        path: plain_path(name)?,
        kind,
        size: size.parse().unwrap_or(0),
        mode: mode_bits(mode),
        mtime,
        owner: Some(owner.to_owned()).filter(|o| o.parse::<u32>().is_err()),
        group: Some(group.to_owned()).filter(|g| g.parse::<u32>().is_err()),
        uid: owner.parse().unwrap_or(0),
        gid: group.parse().unwrap_or(0),
        link,
        hard_link,
        raw: Some(name.to_owned()),
        ordinal: None,
    })
}

fn mode_bits(mode: &str) -> u32 {
    let b = mode.as_bytes();
    let mut bits = 0;
    for (i, (&c, &set)) in b.iter().skip(1).take(9).zip(b"rwx".iter().cycle()).enumerate() {
        let bit = 1 << (8 - i);
        if c == set || (set == b'x' && matches!(c, b's' | b't')) {
            bits |= bit;
        }
        if matches!(c, b's' | b'S' | b't' | b'T') {
            bits |= [0o4000, 0o2000, 0o1000][i / 3];
        }
    }
    bits
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn utc() -> Zone {
        Zone::posix("UTC0").expect("UTC")
    }

    pub(crate) fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        let mut w = zip::ZipWriter::new(&mut out);
        for (name, data) in files {
            // The zip writer defaults to the host system. DOS entries lose Unix modes.
            let options = zip::write::SimpleFileOptions::default()
                .system(zip::System::Unix)
                .unix_permissions(0o640);
            if let Some(dir) = name.strip_suffix('/') {
                w.add_directory(dir, options).unwrap();
            } else {
                w.start_file(*name, options).unwrap();
                w.write_all(data).unwrap();
            }
        }
        w.finish().unwrap();
        out.into_inner()
    }

    pub(crate) fn tar_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (name, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o600);
            h.set_mtime(86_400);
            h.set_username("me").unwrap();
            h.set_groupname("staff").unwrap();
            h.set_cksum();
            b.append_data(&mut h, name, *data).unwrap();
        }
        b.into_inner().unwrap()
    }

    #[test]
    fn member_paths_stay_inside_the_archive() {
        assert_eq!(plain_path("./a/b/").as_deref(), Some("a/b"));
        assert_eq!(plain_path("/etc/passwd").as_deref(), Some("etc/passwd"));
        assert_eq!(plain_path("a/../../x"), None);
        assert_eq!(plain_path("./"), None);
    }

    #[test]
    fn a_hard_link_with_two_possible_boundaries_needs_the_plain_listing() {
        let line = "hrw-r--r--  0 me staff 0 Jan 1 2020 report link to copy link to base";
        assert!(parse_listing(line, &utc(), 0, None).is_none());
        assert!(parse_listing(line, &utc(), 0, Some("other")).is_none());
        for (name, target) in [("report link to copy", "base"), ("report", "copy link to base")] {
            let members = parse_listing(line, &utc(), 0, Some(name)).unwrap();
            assert_eq!(members[0].path, name);
            assert_eq!(members[0].hard_link.as_deref(), Some(target));
        }
    }

    #[test]
    fn bsdtar_listings_read_back() {
        let now = local_seconds(&utc(), (2026, 11, 18), (12, 0, 0));
        let out = "drwxr-xr-x  0 me     staff       0 Nov 18 10:00 dir/\n\
                   -rw-r--r--  0 0      0        1234 Jan  2  2020 dir/my file.txt\n\
                   lrwxrwxrwx  0 me     staff       0 Dec 24 09:30 dir/link -> my file.txt\n\
                   -rwsr-x---  0 me     staff       7 Nov 18 10:00 run\n\
                   hrwsr-x---  0 me     staff       0 Nov 18 10:00 ./again link to ./run\n\
                   -rw-r--r--  0 me     staff      10 Nov 18 10:00 notes link to run\n\
                   garbage\n";
        let members = parse_listing(out, &utc(), now, None).unwrap();
        let shown: Vec<_> = members
            .iter()
            .map(|m| (m.path.as_str(), m.kind, m.size))
            .collect();
        assert_eq!(
            shown,
            [
                ("dir", FileType::Dir, 0),
                ("dir/my file.txt", FileType::Regular, 1234),
                ("dir/link", FileType::Symlink, 0),
                ("run", FileType::Regular, 7),
                ("again", FileType::Regular, 0),
                ("notes link to run", FileType::Regular, 10),
            ]
        );
        assert_eq!(members[4].hard_link.as_deref(), Some("run"));
        assert_eq!(members[5].hard_link, None);
        assert_eq!(
            members[4].raw.as_deref(),
            Some("./again"),
            "bsdtar reads it by its own name"
        );
        assert_eq!(
            members[0].mtime,
            local_seconds(&utc(), (2026, 11, 18), (10, 0, 0))
        );
        assert_eq!(members[1].mtime, local_seconds(&utc(), (2020, 1, 2), (0, 0, 0)));
        assert_eq!(
            members[2].mtime,
            local_seconds(&utc(), (2025, 12, 24), (9, 30, 0)),
            "a date without a year lies within six months of now"
        );
        assert_eq!(members[2].link.as_deref(), Some("my file.txt"));
        assert_eq!(members[3].mode, 0o4750);
        assert_eq!(
            (members[1].owner.as_deref(), members[1].uid),
            (None, 0),
            "a numeric owner is an id"
        );
        assert_eq!(members[0].owner.as_deref(), Some("me"));
    }
}
