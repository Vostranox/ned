// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Recovery format shared by the core and the UI rescue thread. Copies always use UTF-8 and LF.
//! Reserve all `.part` files before writing the manifest so readers cannot remove an active session.
//! Only a synced copy renamed to its final name is ready to restore.

use std::fs::{DirBuilder, File, OpenOptions};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::ops;
use crate::dirs::check_access;
use crate::time::{civil_from_days, days_from_civil};

/// Sessions announced at startup.
pub const RECOVER: &str = "recover";

/// Copies written by the rescue overlay.
pub const RESCUE: &str = "rescue";

pub const MANIFEST: &str = "MANIFEST";

pub const MANIFEST_HEADER: &str = "# copy\tbuffer\tfile\tencoding\tbom\teol\twas\tdisk (copies are UTF-8 with LF line endings, as ned held them)";

/// Byte limit for the buffer name within a filename.
pub const NAME_MAX: usize = 200;

const PART: &str = ".part";

/// Disk contents when the buffer last matched its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disk {
    /// Includes unresolved changes on disk.
    Unknown,
    Missing,
    /// Bytes with this xxh3-128.
    Bytes(u128),
}

impl Disk {
    fn field(self) -> String {
        match self {
            Disk::Unknown => "-".to_owned(),
            Disk::Missing => "missing".to_owned(),
            Disk::Bytes(hash) => format!("{hash:032x}"),
        }
    }

    fn of_field(field: &str) -> Disk {
        match field {
            "missing" => Disk::Missing,
            hash => u128::from_str_radix(hash, 16).map_or(Disk::Unknown, Disk::Bytes),
        }
    }
}

/// Encoding, BOM and line endings apply to the next save. The copy always uses UTF-8 and LF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Document<'a> {
    pub buffer: &'a str,
    pub file: Option<&'a Path>,
    pub encoding: &'a str,
    pub bom: bool,
    pub line_break: &'a str,
    /// Original encoding if a change to encoding, BOM or line endings is pending.
    pub was: Option<&'a str>,
    pub disk: Disk,
}

impl Document<'_> {
    /// A `-` in the first field means we could not reserve a file for this copy.
    pub fn row(&self, copy: Option<&str>) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            copy.map_or_else(|| "-".to_owned(), field),
            field(self.buffer),
            self.file.map_or_else(|| "-".to_owned(), path_field),
            self.encoding,
            if self.bom { "bom" } else { "-" },
            eol_name(self.line_break),
            self.was.unwrap_or("-"),
            self.disk.field(),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Copy {
    pub name: String,
    pub buffer: String,
    pub file: Option<PathBuf>,
    pub encoding: String,
    pub bom: bool,
    pub line_break: &'static str,
    /// Original encoding if a change to encoding, BOM or line endings was pending.
    pub was: Option<String>,
    pub disk: Disk,
}

/// The index refers to the input document.
pub type Fill<'a> = &'a dyn Fn(usize, &mut dyn Write) -> io::Result<()>;

#[derive(Debug)]
pub struct Session {
    dir: PathBuf,
}

impl Session {
    pub fn create(root: &Path, now: SystemTime) -> io::Result<Session> {
        ops::create_dir_all_mode(root, 0o700)?;
        Ok(Session {
            dir: new_dir(root, &utc_stamp(now))?,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Manifest failure prevents all copies. A failed copy does not stop the rest.
    /// `stop` can shorten the result to a prefix of `documents`.
    pub fn write(
        &self,
        documents: &[Document<'_>],
        stop: impl Fn() -> bool,
        fill: Fill<'_>,
    ) -> io::Result<Vec<io::Result<()>>> {
        let parts: Vec<io::Result<String>> = documents
            .iter()
            .enumerate()
            .take_while(|_| !stop())
            .map(|(i, document)| self.make_part(i + 1, document.buffer))
            .collect();
        let mut rows = format!("{MANIFEST_HEADER}\n");
        for (document, part) in documents.iter().zip(&parts) {
            rows.push_str(&document.row(part.as_deref().ok()));
        }
        // Closed before the first copy: on Windows nobody else could read it while it is open.
        let manifest = self.dir.join(MANIFEST);
        write_synced(super::atomic::create_new(&manifest, Some(0o600))?, |out| {
            out.write_all(rows.as_bytes())
        })?;
        let written = parts
            .into_iter()
            .enumerate()
            .take_while(|_| !stop())
            .map(|(i, part)| {
                let copied = part.and_then(|name| self.fill_part(&name, |out| fill(i, out)));
                if let Err(err) = &copied {
                    let note = format!("# {:02} failed: {}\n", i + 1, field(&err.to_string()));
                    let _ = OpenOptions::new()
                        .append(true)
                        .open(&manifest)
                        .and_then(|mut file| file.write_all(note.as_bytes()));
                }
                copied
            })
            .collect();
        // Another ned may have restored all copies and removed the directory.
        if_there(super::atomic::sync_dir(&self.dir))?;
        Ok(written)
    }

    fn make_part(&self, n: usize, buffer: &str) -> io::Result<String> {
        let name = format!("{n:02}-{}", file_name(buffer));
        if self.reserve(&name).is_ok() {
            return Ok(name);
        }
        let plain = format!("{n:02}-buffer");
        self.reserve(&plain).map(|()| plain)
    }

    fn reserve(&self, name: &str) -> io::Result<()> {
        super::atomic::create_new(&self.part(name), Some(0o600)).map(drop)
    }

    fn part(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}{PART}"))
    }

    fn fill_part(&self, name: &str, fill: impl Fn(&mut dyn Write) -> io::Result<()>) -> io::Result<()> {
        let part = self.part(name);
        let filled = OpenOptions::new()
            .write(true)
            .open(&part)
            .and_then(|file| write_synced(file, fill));
        if filled.is_err() {
            // Preserve the write error even if cleanup fails.
            let _ = std::fs::remove_file(&part);
        }
        // Keep a complete part if rename fails, e.g. when another Windows program holds it open.
        filled.and_then(|()| std::fs::rename(&part, self.dir.join(name)))
    }
}

fn write_synced(file: File, fill: impl Fn(&mut dyn Write) -> io::Result<()>) -> io::Result<()> {
    let mut out = io::BufWriter::new(file);
    fill(&mut out)?;
    let file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
    super::atomic::sync_to_disk(&file)
}

/// Expiry starts per copy because others in the same session may still be in progress.
fn announcement(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.seen"))
}

/// Records the first announcement of a copy without moving its expiry on later starts.
pub fn announce(dir: &Path, name: &str) -> io::Result<()> {
    match super::atomic::create_new(&announcement(dir, name), Some(0o600)) {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

fn announced_at(marker: &Path) -> Option<SystemTime> {
    let meta = std::fs::symlink_metadata(marker).ok()?;
    if meta.is_file() && meta.len() == 0 {
        meta.modified().ok()
    } else {
        None
    }
}

/// A missing copy may already have been restored by another ned.
pub fn remove_copy(dir: &Path, name: &str) -> io::Result<()> {
    if_there(std::fs::remove_file(dir.join(name)))?;
    removed_copy(dir, name)
}

/// A recovered document can stay open for a long time. Only retire the exact
/// copy that supplied its text, even if another file took its name meanwhile.
pub fn remove_known_copy(dir: &Path, name: &str, known: &super::Stat, hash: u128) -> io::Result<()> {
    let dir = std::fs::canonicalize(dir)?;
    let path = dir.join(name);
    let Some(now) = super::if_present(super::local::entry_stat(&path))? else {
        return Ok(());
    };
    if !now.is_unchanged(known)
        || now.entry_time != known.entry_time
        || ops::content_hash(super::local::open_regular(&path)?)? != hash
    {
        return Err(super::vfs::changed_meanwhile());
    }
    ops::direct::remove(&path, known)?;
    removed_copy(&dir, name)
}

fn removed_copy(dir: &Path, name: &str) -> io::Result<()> {
    let marker = announcement(dir, name);
    if announced_at(&marker).is_some() {
        if_there(std::fs::remove_file(marker))?;
    }
    if spent(dir) {
        remove_spent(dir);
    }
    Ok(())
}

/// Only expire abandoned sessions. Active writers may still need their `.part` files.
pub fn expire(dir: &Path, cutoff: SystemTime) -> io::Result<()> {
    let manifest = super::if_present(std::fs::read(dir.join(MANIFEST)))?.unwrap_or_default();
    let manifest = String::from_utf8_lossy(&manifest);
    // A crash can cut even the first line short, or come before it.
    if !manifest.starts_with(MANIFEST_HEADER) && !MANIFEST_HEADER.starts_with(&*manifest) {
        return Ok(());
    }
    for copy in parse_manifest(&manifest) {
        if_there(std::fs::remove_file(dir.join(format!("{}{PART}", copy.name))))?;
        let marker = announcement(dir, &copy.name);
        if announced_at(&marker).is_some_and(|at| at < cutoff) {
            if_there(std::fs::remove_file(dir.join(copy.name)))?;
            if_there(std::fs::remove_file(marker))?;
        }
    }
    let mut left = false;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let empty = || {
            entry
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.len() == 0)
        };
        // Before the manifest is complete, every reserved part is still empty.
        // After that a file ending in ".part" can itself be a complete copy.
        if !manifest.ends_with('\n') && entry.file_name().to_string_lossy().ends_with(PART) && empty() {
            if_there(std::fs::remove_file(entry.path()))?;
        } else {
            left |= entry.file_name() != MANIFEST;
        }
    }
    if !left {
        remove_spent(dir);
    }
    Ok(())
}

/// Cleanup failure only needs logging once no recoverable text remains.
fn remove_spent(dir: &Path) {
    let gone = if_there(std::fs::remove_file(dir.join(MANIFEST))).and_then(|()| std::fs::remove_dir(dir));
    if let Err(err) = if_there(gone) {
        tracing::warn!(target: "ned_platform", dir = %dir.display(), "an empty recovery session stays: {err}");
    }
}

/// A directory listing can miss both names during a rename. Check each part before its final name.
fn spent(dir: &Path) -> bool {
    let gone = |name: &str| {
        std::fs::symlink_metadata(dir.join(name)).is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    };
    std::fs::read_to_string(dir.join(MANIFEST)).is_ok_and(|manifest| {
        parse_manifest(&manifest)
            .iter()
            .all(|copy| gone(&format!("{}{PART}", copy.name)) && gone(&copy.name))
    }) && std::fs::read_dir(dir)
        .is_ok_and(|mut entries| entries.all(|entry| entry.is_ok_and(|entry| entry.file_name() == MANIFEST)))
}

fn if_there(removed: io::Result<()>) -> io::Result<()> {
    super::if_present(removed).map(drop)
}

/// Session names must be unique even if the clock goes backwards, since readers remove copies
/// by name. Privacy relies on the private root.
fn new_dir(root: &Path, stamp: &str) -> io::Result<PathBuf> {
    check_access(root)?;
    loop {
        // Every `RandomState` has random keys of its own.
        let random = RandomState::new().hash_one(std::process::id());
        let dir = root.join(format!("{stamp}-{random:016x}"));
        match DirBuilder::new().create(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
}

/// Windows drops trailing dots and spaces.
pub fn file_name(name: &str) -> String {
    file_name_for(name, cfg!(windows))
}

fn file_name_for(name: &str, windows: bool) -> String {
    let refused = |c: char| c == '/' || c == '\\' || c.is_control() || windows && "<>:\"|?*".contains(c);
    let mut cleaned: String = name.chars().map(|c| if refused(c) { '_' } else { c }).collect();
    let cut = (0..=NAME_MAX.min(cleaned.len()))
        .rev()
        .find(|i| cleaned.is_char_boundary(*i))
        .unwrap_or(0);
    cleaned.truncate(cut);
    if cleaned.trim_matches('.').is_empty() {
        return "buffer".to_owned();
    }
    if windows && cleaned.ends_with(['.', ' ']) {
        cleaned.pop();
        cleaned.push('_');
    }
    cleaned
}

pub fn field(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

pub fn unfield(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    unescape(text, |unit| out.push(unit.unwrap_or(char::REPLACEMENT_CHARACTER)));
    out
}

/// Escape non-Unicode bytes (Unix) or UTF-16 units (Windows) as `\x` followed by hex digits and `;`.
pub fn path_field(path: &Path) -> String {
    let mut out = String::new();
    #[cfg(unix)]
    {
        use std::fmt::Write as _;
        use std::os::unix::ffi::OsStrExt as _;
        for chunk in path.as_os_str().as_bytes().utf8_chunks() {
            out.push_str(&field(chunk.valid()));
            for byte in chunk.invalid() {
                let _ = write!(out, "\\x{byte:02x};");
            }
        }
    }
    #[cfg(windows)]
    {
        use std::fmt::Write as _;
        use std::os::windows::ffi::OsStrExt as _;
        for unit in char::decode_utf16(path.as_os_str().encode_wide()) {
            match unit {
                Ok(c) => out.push_str(&field(c.encode_utf8(&mut [0; 4]))),
                Err(lone) => {
                    let _ = write!(out, "\\x{:04x};", lone.unpaired_surrogate());
                }
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    out.push_str(&field(&path.to_string_lossy()));
    out
}

pub fn unfield_path(text: &str) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        let mut bytes = Vec::with_capacity(text.len());
        unescape(text, |unit| match unit {
            Ok(c) => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            Err(byte) => bytes.extend(u8::try_from(byte)),
        });
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt as _;
        let mut units = Vec::with_capacity(text.len());
        unescape(text, |unit| match unit {
            Ok(c) => units.extend_from_slice(c.encode_utf16(&mut [0; 2])),
            Err(unit) => units.push(unit),
        });
        PathBuf::from(std::ffi::OsString::from_wide(&units))
    }
    #[cfg(not(any(unix, windows)))]
    PathBuf::from(unfield(text))
}

fn unescape(text: &str, mut take: impl FnMut(Result<char, u16>)) {
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            take(Ok(c));
            continue;
        }
        match chars.next() {
            Some('t') => take(Ok('\t')),
            Some('n') => take(Ok('\n')),
            Some('r') => take(Ok('\r')),
            Some('x') => {
                let digits: String = chars.by_ref().take_while(|c| *c != ';').collect();
                if let Ok(unit) = u16::from_str_radix(&digits, 16) {
                    take(Err(unit));
                }
            }
            Some(other) => take(Ok(other)),
            None => take(Ok('\\')),
        }
    }
}

pub fn eol_name(line_break: &str) -> &'static str {
    match line_break {
        "\r\n" => "CRLF",
        "\r" => "CR",
        _ => "LF",
    }
}

fn line_break_named(name: &str) -> Option<&'static str> {
    match name {
        "LF" => Some("\n"),
        "CRLF" => Some("\r\n"),
        "CR" => Some("\r"),
        _ => None,
    }
}

/// A manifest row can precede its copy. Check that the final file exists before restoring.
pub fn parse_manifest(text: &str) -> Vec<Copy> {
    text.split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'))
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let [name, buffer, file, encoding, bom, eol, was, disk] = fields[..] else {
                return None;
            };
            (name != "-").then(|| Copy {
                name: unfield(name),
                buffer: unfield(buffer),
                file: (file != "-").then(|| unfield_path(file)),
                encoding: encoding.to_owned(),
                bom: bom == "bom",
                // A copy is never dropped for its settings: an unknown line ending reads as LF.
                line_break: line_break_named(eol).unwrap_or("\n"),
                was: (was != "-").then(|| was.to_owned()),
                disk: Disk::of_field(disk),
            })
        })
        .collect()
}

pub fn utc_stamp(now: SystemTime) -> String {
    let elapsed = now.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let secs = elapsed.as_secs();
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = civil_from_days(i64::try_from(days).unwrap_or(0));
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}.{:09}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        elapsed.subsec_nanos()
    )
}

/// Only directories named `YYYYMMDDTHHMMSS.fffffffffZ-` plus 16 lowercase hex digits are ours.
pub fn stamp_time(name: &str) -> Option<SystemTime> {
    let (stamp, random) = name.split_once('-')?;
    if random.len() != 16 || !random.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| stamp.get(range)?.parse::<i64>().ok();
    if stamp.len() != 26 || stamp.as_bytes()[8] != b'T' || !stamp.ends_with('Z') {
        return None;
    }
    let days = days_from_civil(digits(0..4)?, digits(4..6)?, digits(6..8)?);
    let secs = days * 86_400 + digits(9..11)? * 3600 + digits(11..13)? * 60 + digits(13..15)?;
    let nanos = stamp.get(16..25)?.parse().ok()?;
    let at = SystemTime::UNIX_EPOCH.checked_add(Duration::new(u64::try_from(secs).ok()?, nanos))?;
    (utc_stamp(at) == stamp).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-rescue-format-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn document(buffer: &str) -> Document<'_> {
        Document {
            buffer,
            file: None,
            encoding: "UTF-8",
            bom: false,
            line_break: "\n",
            was: None,
            disk: Disk::Unknown,
        }
    }

    fn write(session: &Session, names: &[&str]) -> Vec<io::Result<()>> {
        let documents: Vec<Document<'_>> = names.iter().map(|name| document(name)).collect();
        session
            .write(&documents, || false, &|i, out| out.write_all(names[i].as_bytes()))
            .expect("a MANIFEST")
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("the session")
            .map(|e| e.expect("an entry").file_name().into_string().expect("a name"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_collision_on_both_names_never_changes_either_file() {
        let root = scratch("taken");
        let session = Session::create(&root, SystemTime::UNIX_EPOCH).unwrap();
        let paths = ["01-document.part", "01-buffer.part"].map(|name| session.dir().join(name));
        for path in &paths {
            std::fs::write(path, b"existing").unwrap();
        }
        let written = write(&session, &["document", "next"]);
        assert_eq!(
            written[0].as_ref().unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(written[1].is_ok(), "the others are still copied");
        for path in paths {
            assert_eq!(std::fs::read(path).unwrap(), b"existing");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_cannot_redirect_a_rescue_copy() {
        let root = scratch("link");
        let session = Session::create(&root, SystemTime::UNIX_EPOCH).unwrap();
        let other = root.join("other");
        std::os::unix::fs::symlink(&other, session.dir().join("01-a.part")).unwrap();
        assert!(write(&session, &["a"])[0].is_ok());
        assert!(session.dir().join("01-buffer").exists());
        assert!(!other.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_session_lists_its_copies_and_reads_back() {
        let root = scratch("session");
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_762_856_430);
        let session = Session::create(&root, at).expect("a session");
        let dir = session.dir().to_owned();
        assert_eq!(stamp_time(dir.file_name().unwrap().to_str().unwrap()), Some(at));
        let source = Document {
            file: Some(Path::new("/src/a\tb.rs")),
            bom: true,
            line_break: "\r\n",
            was: Some("windows-1252"),
            disk: Disk::Bytes(0xab),
            ..document("a.rs<2>")
        };
        let texts = ["fn main() {}\n", "a draft"];
        let written = session
            .write(&[source, document("Untitled")], || false, &|i, out| {
                out.write_all(texts[i].as_bytes())
            })
            .expect("written");
        assert!(written.iter().all(Result::is_ok));
        let name = format!("01-{}", file_name("a.rs<2>"));
        let manifest = std::fs::read_to_string(dir.join(MANIFEST)).expect("a manifest");
        assert!(manifest.starts_with(MANIFEST_HEADER));
        let hash = format!("{:032x}", 0xab);
        assert!(manifest.contains(&format!(
            "{name}\ta.rs<2>\t/src/a\\tb.rs\tUTF-8\tbom\tCRLF\twindows-1252\t{hash}\n"
        )));
        assert!(manifest.contains("02-Untitled\tUntitled\t-\tUTF-8\t-\tLF\t-\t-\n"));
        let copies = parse_manifest(&manifest);
        assert_eq!(
            copies,
            [
                Copy {
                    name,
                    buffer: "a.rs<2>".into(),
                    file: Some(PathBuf::from("/src/a\tb.rs")),
                    encoding: "UTF-8".into(),
                    bom: true,
                    line_break: "\r\n",
                    was: Some("windows-1252".into()),
                    disk: Disk::Bytes(0xab),
                },
                Copy {
                    name: "02-Untitled".into(),
                    buffer: "Untitled".into(),
                    file: None,
                    encoding: "UTF-8".into(),
                    bom: false,
                    line_break: "\n",
                    was: None,
                    disk: Disk::Unknown,
                }
            ]
        );
        for (copy, text) in copies.iter().zip(texts) {
            assert_eq!(
                std::fs::read_to_string(dir.join(&copy.name)).expect("a copy"),
                text
            );
        }
        std::fs::remove_dir_all(&root).expect("cleaned");
    }

    #[test]
    fn a_copy_cut_short_leaves_no_file_and_is_written_once() {
        let root = scratch("cut-short");
        let session = Session::create(&root, SystemTime::UNIX_EPOCH).expect("a session");
        let tries = std::cell::Cell::new(0);
        let full_disk = |_: usize, out: &mut dyn Write| {
            tries.set(tries.get() + 1);
            out.write_all(&[b'x'; 64 * 1024])?;
            Err(io::Error::other("no space left"))
        };
        let written = session
            .write(&[document("big.txt")], || false, &full_disk)
            .expect("listed");
        assert_eq!(
            written[0].as_ref().expect_err("the write fails").to_string(),
            "no space left"
        );
        assert_eq!(tries.get(), 1, "no second write under the plain name");
        assert_eq!(files(session.dir()), [MANIFEST], "the partial copy went");
        let manifest = std::fs::read_to_string(session.dir().join(MANIFEST)).unwrap();
        assert!(manifest.ends_with("# 01 failed: no space left\n"), "{manifest}");
        std::fs::remove_dir_all(&root).expect("cleaned");
    }

    #[test]
    fn a_whole_copy_that_cannot_get_its_name_keeps_its_text() {
        let root = scratch("unnamed");
        let session = Session::create(&root, SystemTime::UNIX_EPOCH).expect("a session");
        // A directory in the copy's place refuses the rename on every platform.
        std::fs::create_dir(session.dir().join("01-a")).expect("in the way");
        std::fs::write(session.dir().join("01-a").join("x"), "x").expect("in the way");
        let written = write(&session, &["a", "b"]);
        assert!(written[0].is_err() && written[1].is_ok(), "{written:?}");
        let part = std::fs::read_to_string(session.dir().join("01-a.part")).expect("the text");
        assert_eq!(part, "a");
        std::fs::remove_dir_all(&root).expect("cleaned");
    }

    #[test]
    fn taking_a_copy_from_a_session_still_being_written_leaves_the_rest() {
        let root = scratch("taken-early");
        let session = Session::create(&root, SystemTime::UNIX_EPOCH).expect("a session");
        let dir = session.dir().to_owned();
        let written = session
            .write(&[document("a"), document("b")], || false, &|i, out| {
                if i == 1 {
                    remove_copy(&dir, "01-a").expect("another ned restored it");
                }
                out.write_all(b"text")
            })
            .expect("written");
        assert!(written.iter().all(Result::is_ok), "{written:?}");
        assert_eq!(files(&dir), ["02-b", MANIFEST]);
        remove_copy(&dir, "01-a").expect("gone already");
        announce(&dir, "02-b").expect("announced");
        remove_copy(&dir, "02-b").expect("removed");
        assert!(!dir.exists(), "the session goes with its last copy");
        remove_copy(&dir, "02-b").expect("gone already");
        std::fs::remove_dir_all(&root).expect("cleaned");
    }

    #[test]
    fn a_late_removal_cannot_reach_a_later_session() {
        let root = scratch("identity");
        let written = |at| {
            let session = Session::create(&root, at).expect("a session");
            write(&session, &["Untitled"]);
            session.dir().to_owned()
        };
        let old = written(SystemTime::UNIX_EPOCH);
        remove_copy(&old, "01-Untitled").expect("one ned restored it");
        assert!(!old.exists());
        let new = written(SystemTime::UNIX_EPOCH);
        remove_copy(&old, "01-Untitled").expect("another ned, late");
        assert_eq!(files(&new), ["01-Untitled", MANIFEST]);
        std::fs::remove_dir_all(&root).expect("cleaned");
    }

    #[test]
    fn an_old_session_goes_only_as_far_as_it_is_known() {
        let root = scratch("expired");
        let made = |names: &[&str]| {
            let session = Session::create(&root, SystemTime::UNIX_EPOCH).expect("a session");
            if !names.is_empty() {
                write(&session, names);
            }
            session.dir().to_owned()
        };
        let cutoff = SystemTime::now() + Duration::from_secs(60);
        let whole = made(&["a", "b"]);
        announce(&whole, "01-a").unwrap();
        announce(&whole, "02-b").unwrap();
        std::fs::write(whole.join("02-b.part"), "cut short").unwrap();
        expire(&whole, cutoff).expect("expired");
        assert!(!whole.exists());

        for first in [None, Some(""), Some("# copy\tbuf")] {
            let cut_off = made(&[]);
            std::fs::write(cut_off.join("01-a.part"), "").unwrap();
            if let Some(first) = first {
                std::fs::write(cut_off.join(MANIFEST), first).unwrap();
            }
            expire(&cut_off, cutoff).expect("expired");
            assert!(!cut_off.exists(), "{first:?}");
        }

        let unlisted = made(&["a"]);
        announce(&unlisted, "01-a").unwrap();
        std::fs::write(unlisted.join("02-b"), "a text").unwrap();
        std::fs::write(unlisted.join("03-c.part"), "a text").unwrap();
        expire(&unlisted, cutoff).expect("expired");
        assert_eq!(files(&unlisted), ["02-b", "03-c.part", MANIFEST]);

        let another = made(&[]);
        std::fs::write(another.join(MANIFEST), "# another format\n01-a\n").unwrap();
        std::fs::write(another.join("01-a.part"), "").unwrap();
        expire(&another, cutoff).expect("left alone");
        assert_eq!(files(&another), ["01-a.part", MANIFEST]);
        std::fs::remove_dir_all(&root).expect("cleaned");
    }

    #[test]
    fn a_path_that_is_no_unicode_comes_back_exactly() {
        for file in [
            PathBuf::from(crate::test_tools::not_unicode("/src/a", "\tb.rs")),
            PathBuf::from("/src/a\u{fffd}\\x41;.rs"),
        ] {
            let row = Document {
                file: Some(&file),
                ..document("a")
            }
            .row(Some("01-a"));
            assert_eq!(parse_manifest(&row)[0].file.as_ref(), Some(&file), "{row}");
        }
    }
}
