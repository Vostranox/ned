// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Journals are append-only JSONL stores for histories, recent files and frecency.
//! Lock each batch and recheck the file identity after locking.
//! Replay stops at the last newline. A writer can finish a torn line under lock.
//! Appends are durable only after [`Journal::flush_to_disk`].

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::marker::PhantomData;
use std::ops::Range;
use std::path::{Path, PathBuf};

use ned_base::ErrorKind;
use ned_platform::fs::local::{file_id, path_id};
use ned_platform::fs::{FileId, ops};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::StoreError;
use crate::atomic::{STATE_FILE_MODE, ensure_parent, rename_aside, replace_state};
use crate::lock::lock_exclusive;
use crate::migrate::{check, keep_backup};

pub trait Record: Serialize + DeserializeOwned + Send + 'static {
    const FORMAT: &'static str;
    const VERSION: u32;

    /// Replay skips records that fail migration.
    fn migrate(v: serde_json::Value, from: u32) -> Result<Self, StoreError> {
        crate::migrate::from_value(v, from)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ReplayStats {
    pub records: usize,
    /// Unreadable complete lines.
    pub skipped: usize,
}

impl ReplayStats {
    fn include(&mut self, more: Self) {
        self.records += more.records;
        self.skipped += more.skipped;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Tailed {
    pub stats: ReplayStats,
    /// The file was replaced. Discard earlier results before using this batch.
    pub reset: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen<R> {
    /// Discard earlier records. The entire replacement file follows.
    Reset,
    Record(R),
}

#[derive(Serialize, Deserialize)]
struct Header {
    format: String,
    version: u32,
}

const MAX_REOPENS: usize = 64;

const HEADER_SCAN_BYTES: usize = 64 << 10;

/// Byte ranges to skip when reading other instances' appends.
#[derive(Debug, Default)]
struct OwnLines {
    id: Option<FileId>,
    /// Sorted, disjoint byte ranges. Adjacent appends share one.
    ranges: Vec<Range<u64>>,
}

struct Lines {
    end: u64,
    stats: ReplayStats,
    /// Includes our own appends and skipped records, excluding the header and blank lines.
    count: usize,
    torn: bool,
}

#[derive(Debug)]
pub struct Journal<R: Record> {
    path: PathBuf,
    /// How far the file `id` was read: the end of its last complete line.
    offset: u64,
    id: Option<FileId>,
    lines: usize,
    own: Mutex<OwnLines>,
    /// Replay found a torn line or an append stopped just before its final newline.
    unfinished: bool,
    renamed_aside: Option<PathBuf>,
    _record: PhantomData<fn() -> R>,
}

impl<R: Record> Journal<R> {
    /// Set invalid journals aside and migrate older ones. Use `replay_newer` for newer versions.
    pub fn open(path: PathBuf) -> Result<Self, StoreError> {
        ensure_parent(&path)?;
        let mut journal = Self {
            path,
            offset: 0,
            id: None,
            lines: 0,
            own: Mutex::new(OwnLines::default()),
            unfinished: false,
            renamed_aside: None,
            _record: PhantomData,
        };
        journal.prepare()?;
        Ok(journal)
    }

    /// Read only the records this version understands, leaving the file untouched.
    pub fn replay_newer(path: &Path, mut f: impl FnMut(R)) -> Result<ReplayStats, StoreError> {
        let bytes = fs::read(path).map_err(|err| StoreError::io(path, &err))?;
        let header = |line: &[u8]| match serde_json::from_slice::<Header>(line) {
            Ok(header) if header.format == R::FORMAT => Ok(R::VERSION),
            Ok(header) => Err(StoreError::corrupt(
                path,
                format!("its format is `{}`, not `{}`", header.format, R::FORMAT),
            )),
            Err(_) => Err(StoreError::corrupt(path, "its header line is unreadable")),
        };
        scan(&bytes, 0, &[], header, &mut f).map(|lines| lines.stats)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn renamed_aside(&self) -> Option<&Path> {
        self.renamed_aside.as_deref()
    }

    /// The line count up to the read offset, excluding the header and empty lines.
    /// A direct [`Journal::append`] counts once the reader passes it.
    pub fn lines(&self) -> usize {
        self.lines
    }

    /// Subsequent `tail` and `sync` calls skip this record.
    pub fn append(&self, r: &R) -> Result<(), StoreError> {
        let line = self.encode(std::slice::from_ref(r))?;
        let mut file = self.open_locked()?;
        let len = self.len_of(&file)?;
        let id = self.id_of(&file)?;
        if len > 0 && (self.offset == 0 || self.replaced(id, len)) {
            let header = self.header_of(&mut file)?;
            if check(&self.path, &header.format, header.version, R::FORMAT, R::VERSION)?.is_some() {
                return Err(StoreError::corrupt(&self.path, "the journal needs migration"));
            }
        }
        let mut out = Vec::with_capacity(line.len() + 64);
        if len == 0 {
            out.extend(header_line::<R>());
        } else if !ends_with_newline(&mut file, len).map_err(|err| self.io(&err))? {
            out.push(b'\n');
        }
        let start = len + out.len() as u64;
        out.extend(line);
        file.write_all(&out).map_err(|err| self.io(&err))?;
        let mut own = self.own.lock();
        if own.id != id {
            *own = OwnLines {
                id,
                ranges: Vec::new(),
            };
        }
        let end = len + out.len() as u64;
        match own.ranges.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => own.ranges.push(start..end),
        }
        Ok(())
    }

    /// Reads every record from the start, this journal's own appends included.
    pub fn replay(&mut self, mut f: impl FnMut(R)) -> Result<ReplayStats, StoreError> {
        let mut file = File::open(&self.path).map_err(|err| self.io(&err))?;
        let id = self.id_of(&file)?;
        let read = self.read_records(&mut file, 0, &[], &mut f)?;
        self.id = id;
        self.read_past(read.end);
        self.lines = read.count;
        self.unfinished = read.torn;
        Ok(read.stats)
    }

    pub fn ends_unfinished(&self) -> bool {
        self.unfinished
    }

    /// Finish the last line under lock. A writer may have stopped just before the newline.
    pub fn recover_tail(&mut self, mut seen: impl FnMut(Seen<R>)) -> Result<ReplayStats, StoreError> {
        let mut file = self.open_locked()?;
        let read = self.read_since(&mut file, &mut seen)?;
        let mut stats = read.stats;
        if read.torn {
            file.write_all(b"\n").map_err(|err| self.io(&err))?;
            stats.include(self.read_since(&mut file, &mut seen)?.stats);
        }
        self.unfinished = false;
        Ok(stats)
    }

    /// Skips our own appends. Check [`Tailed::reset`] before combining results with earlier reads.
    pub fn tail(&mut self, mut f: impl FnMut(R)) -> Result<Tailed, StoreError> {
        let mut file = File::open(&self.path).map_err(|err| self.io(&err))?;
        let mut reset = false;
        let read = self.read_since(&mut file, &mut |event| match event {
            Seen::Reset => reset = true,
            Seen::Record(r) => f(r),
        })?;
        Ok(Tailed {
            stats: read.stats,
            reset,
        })
    }

    /// Only commit the cursor and announce a replacement after the read and header check succeed.
    fn read_since(&mut self, file: &mut File, seen: &mut impl FnMut(Seen<R>)) -> Result<Lines, StoreError> {
        let id = self.id_of(file)?;
        let reset = self.replaced(id, self.len_of(file)?);
        let from = if reset { 0 } else { self.offset };
        let own = self.own.get_mut();
        let skip = if own.id == id {
            own.ranges.clone()
        } else {
            Vec::new()
        };
        let mut announce = reset;
        let read = self.read_records(file, from, &skip, &mut |record| {
            if std::mem::take(&mut announce) {
                seen(Seen::Reset);
            }
            seen(Seen::Record(record));
        })?;
        if announce {
            seen(Seen::Reset);
        }
        self.id = id;
        self.read_past(read.end);
        self.lines = if reset {
            read.count
        } else {
            self.lines + read.count
        };
        Ok(read)
    }

    /// Under one lock, read other instances' appends, then write `mine` and advance past it.
    /// Records already delivered stay read on a write failure. A [`StoreError::PartialAppend`]
    /// reports how many leading records of `mine` were written.
    pub fn sync(&mut self, mine: &[R], mut seen: impl FnMut(Seen<R>)) -> Result<ReplayStats, StoreError> {
        let lines = self.encode(mine)?;
        self.sync_with(!mine.is_empty(), &mut seen, |_| Ok((lines, mine.len())))
    }

    /// `settle` can remove superseded records from `mine` under lock after `seen` runs.
    /// Remove unencodable records from the batch too, so partial writes and retries
    /// count exactly the same records as the bytes on disk.
    pub fn sync_settled(
        &mut self,
        mine: &mut Vec<R>,
        mut seen: impl FnMut(Seen<R>),
        settle: impl FnOnce(&mut Vec<R>),
    ) -> Result<ReplayStats, StoreError> {
        let writes = !mine.is_empty();
        self.sync_with(writes, &mut seen, |journal| {
            settle(mine);
            let mut lines = Vec::new();
            mine.retain(|record| {
                let start = lines.len();
                if let Err(err) = journal.encode_record(record, &mut lines) {
                    lines.truncate(start);
                    tracing::warn!(target: "ned_store", "skipping a journal record: {err}");
                    return false;
                }
                true
            });
            Ok((lines, mine.len()))
        })
    }

    fn sync_with(
        &mut self,
        writes: bool,
        seen: &mut impl FnMut(Seen<R>),
        mine: impl FnOnce(&Self) -> Result<(Vec<u8>, usize), StoreError>,
    ) -> Result<ReplayStats, StoreError> {
        let mut file = self.open_locked()?;
        let read = self.read_since(&mut file, seen)?;
        let mut stats = read.stats;
        if read.torn && (writes || !self.own.get_mut().ranges.is_empty()) {
            // Under the lock, a fragment must be abandoned. Decode it as replay would.
            file.write_all(b"\n").map_err(|err| self.io(&err))?;
            stats.include(self.read_since(&mut file, seen)?.stats);
        }
        self.unfinished = false;
        let (lines, count) = mine(&*self)?;
        if count == 0 {
            return Ok(stats);
        }
        if self.offset == 0 {
            let header = header_line::<R>();
            file.write_all(&header).map_err(|err| self.io(&err))?;
            self.read_past(header.len() as u64);
        }
        self.append_batch(&mut file, &lines, count)?;
        Ok(stats)
    }

    /// Leave the cursor before a partial line so the next append can separate it from the retry.
    fn append_batch(&mut self, file: &mut impl Write, bytes: &[u8], count: usize) -> Result<(), StoreError> {
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let err = match file.write(remaining) {
                Ok(0) => io::ErrorKind::WriteZero.into(),
                Ok(n) => {
                    remaining = &remaining[n..];
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => err,
            };
            let prefix = &bytes[..bytes.len() - remaining.len()];
            let end = prefix.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
            let mut written = prefix[..end].iter().filter(|&&b| b == b'\n').count();
            self.read_past(self.offset + end as u64);
            self.lines += written;
            if remaining[0] == b'\n' && end < prefix.len() {
                // All the JSON reached disk. The next sync supplies the newline and skips our
                // record, even if another editor finished the line first.
                let own = self.own.get_mut();
                own.id = self.id;
                own.ranges
                    .push(self.offset..self.offset + (prefix.len() - end) as u64);
                written += 1;
                self.unfinished = true;
            }
            let error = self.io(&err);
            return Err(if written == 0 {
                error
            } else {
                StoreError::PartialAppend {
                    written,
                    source: Box::new(error),
                }
            });
        }
        self.read_past(self.offset + bytes.len() as u64);
        self.lines += count;
        Ok(())
    }

    /// `rebuild` receives the entire file under lock, including other instances' appends.
    pub fn compact(&mut self, rebuild: impl FnOnce(Vec<R>) -> Vec<R>) -> Result<ReplayStats, StoreError> {
        let mut file = self.open_locked()?;
        let mut all = Vec::new();
        let mut collect = |r| all.push(r);
        let read = self.read_records(&mut file, 0, &[], &mut collect)?;
        let mut stats = read.stats;
        if read.torn {
            // A short write may have committed the record up to its final newline.
            file.write_all(b"\n").map_err(|err| self.io(&err))?;
            stats.include(self.read_records(&mut file, read.end, &[], &mut collect)?.stats);
        }
        let kept = rebuild(all);
        self.rewrite(&kept)?;
        // Hold the old file's lock through replacement so waiting writers reopen the new file.
        drop(file);
        Ok(stats)
    }

    #[cfg(test)]
    pub(crate) fn append_without_last_newline(&mut self, records: &[R]) -> StoreError {
        let lines = self.encode(records).unwrap();
        let mut prefix = vec![0; lines.len() - 1];
        let err = self
            .append_batch(&mut prefix.as_mut_slice(), &lines, records.len())
            .unwrap_err();
        ops::open_append(&self.path, STATE_FILE_MODE)
            .unwrap()
            .write_all(&prefix)
            .unwrap();
        err
    }

    pub fn flush_to_disk(&self) -> Result<(), StoreError> {
        ops::sync_file(&self.path).map_err(|err| self.io(&err))
    }

    fn replaced(&self, id: Option<FileId>, len: u64) -> bool {
        (self.id.is_some() || self.offset > 0) && (id.is_none() || id != self.id || len < self.offset)
    }

    /// The file is read up to `offset`. Only now retire ranges belonging to the previous file.
    fn read_past(&mut self, offset: u64) {
        self.offset = offset;
        let own = self.own.get_mut();
        if own.id != self.id {
            own.id = self.id;
            own.ranges.clear();
        } else {
            own.ranges.retain(|range| range.end > offset);
        }
    }

    fn prepare(&mut self) -> Result<(), StoreError> {
        let mut file = self.open_locked()?;
        let len = self.len_of(&file)?;
        if len == 0 {
            file.write_all(&header_line::<R>()).map_err(|err| self.io(&err))?;
            self.id = self.id_of(&file)?;
            return Ok(());
        }
        let found = self
            .header_of(&mut file)
            .and_then(|header| check(&self.path, &header.format, header.version, R::FORMAT, R::VERSION));
        match found {
            Ok(None) => Ok(()),
            Ok(Some(from)) => {
                keep_backup(&self.path, from)?;
                let mut all = Vec::new();
                let read = self.read_records(&mut file, 0, &[], &mut |r| all.push(r))?;
                if read.stats.skipped > 0 {
                    tracing::warn!(
                        target: "ned_store",
                        "{}: {} unreadable lines dropped in the migration from version {from}",
                        self.path.display(),
                        read.stats.skipped
                    );
                }
                self.rewrite(&all)?;
                // Opening through migration leaves every migrated line for the first reader.
                self.offset = 0;
                self.lines = 0;
                Ok(())
            }
            Err(StoreError::Corrupt { reason, .. }) => {
                let aside = rename_aside(&self.path, "corrupt")?;
                tracing::warn!(
                    target: "ned_store",
                    "{} is corrupt ({reason}); it is kept as {} and started anew",
                    self.path.display(),
                    aside.display()
                );
                self.renamed_aside = Some(aside);
                drop(file);
                self.prepare()
            }
            Err(err) => Err(err),
        }
    }

    fn rewrite(&mut self, records: &[R]) -> Result<(), StoreError> {
        let mut data = header_line::<R>();
        data.extend(self.encode(records)?);
        self.id = replace_state(&self.path, &data)?;
        self.offset = data.len() as u64;
        self.lines = records.len();
        *self.own.get_mut() = OwnLines::default();
        Ok(())
    }

    /// Compaction can replace the file while we wait for the lock.
    fn open_locked(&self) -> Result<File, StoreError> {
        for _ in 0..MAX_REOPENS {
            let file = ops::open_append(&self.path, STATE_FILE_MODE).map_err(|err| self.io(&err))?;
            lock_exclusive(&file, &self.path)?;
            if self.still_current(&file)? {
                return Ok(file);
            }
        }
        Err(StoreError::Io {
            path: self.path.clone(),
            kind: ErrorKind::Busy,
            message: "replaced too often while waiting for its lock".to_owned(),
        })
    }

    /// Only a vanished or replaced path is a reason to reopen after locking.
    fn still_current(&self, file: &File) -> Result<bool, StoreError> {
        let locked = self.id_of(file)?;
        let current = ned_platform::fs::if_present(path_id(&self.path)).map_err(|err| self.io(&err))?;
        Ok(current == Some(locked))
    }

    fn read_records(
        &self,
        file: &mut File,
        from: u64,
        own: &[Range<u64>],
        f: &mut dyn FnMut(R),
    ) -> Result<Lines, StoreError> {
        file.seek(SeekFrom::Start(from)).map_err(|err| self.io(&err))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|err| self.io(&err))?;
        let header = |line: &[u8]| {
            let header: Header = serde_json::from_slice(line)
                .map_err(|_| StoreError::corrupt(&self.path, "its header line is unreadable"))?;
            check(&self.path, &header.format, header.version, R::FORMAT, R::VERSION)?;
            Ok(header.version)
        };
        if from == 0 && !bytes.is_empty() && !bytes.contains(&b'\n') {
            header(&bytes)?;
        }
        scan(&bytes, from, own, header, f)
    }

    fn header_of(&self, file: &mut File) -> Result<Header, StoreError> {
        file.seek(SeekFrom::Start(0)).map_err(|err| self.io(&err))?;
        let mut first = Vec::new();
        let mut chunk = [0u8; 512];
        while !first.contains(&b'\n') && first.len() < HEADER_SCAN_BYTES {
            let n = file.read(&mut chunk).map_err(|err| self.io(&err))?;
            if n == 0 {
                break;
            }
            first.extend_from_slice(&chunk[..n]);
        }
        let line = first.split(|b| *b == b'\n').next().unwrap_or_default();
        serde_json::from_slice(line).map_err(|err| StoreError::corrupt(&self.path, format!("header: {err}")))
    }

    fn encode(&self, records: &[R]) -> Result<Vec<u8>, StoreError> {
        let mut out = Vec::new();
        for record in records {
            self.encode_record(record, &mut out)?;
        }
        Ok(out)
    }

    fn encode_record(&self, record: &R, out: &mut Vec<u8>) -> Result<(), StoreError> {
        serde_json::to_writer(&mut *out, record).map_err(|err| StoreError::Io {
            path: self.path.clone(),
            kind: ErrorKind::InvalidArgument,
            message: format!("cannot encode a record: {err}"),
        })?;
        out.push(b'\n');
        Ok(())
    }

    fn id_of(&self, file: &File) -> Result<Option<FileId>, StoreError> {
        file_id(file).map_err(|err| self.io(&err))
    }

    fn len_of(&self, file: &File) -> Result<u64, StoreError> {
        file.metadata()
            .map(|meta| meta.len())
            .map_err(|err| self.io(&err))
    }

    fn io(&self, err: &io::Error) -> StoreError {
        StoreError::io(&self.path, err)
    }
}

/// Only a scan from byte zero reads the version. Later reads assume migration is complete.
fn scan<R: Record>(
    bytes: &[u8],
    from: u64,
    own: &[Range<u64>],
    header: impl FnOnce(&[u8]) -> Result<u32, StoreError>,
    f: &mut dyn FnMut(R),
) -> Result<Lines, StoreError> {
    let complete = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
    let mut header = Some(header);
    let mut version = R::VERSION;
    let (mut stats, mut count) = (ReplayStats::default(), 0);
    // Lines and ranges both come in file order: one pass over each.
    let mut own = own.iter().peekable();
    let mut at = from;
    for line in bytes[..complete].split_inclusive(|b| *b == b'\n') {
        let start = at;
        at += line.len() as u64;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if start == 0 {
            if let Some(check) = header.take() {
                version = check(line)?;
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        count += 1;
        while own.next_if(|range| range.end <= start).is_some() {}
        if own.peek().is_some_and(|range| range.contains(&start)) {
            continue;
        }
        match decode::<R>(line, version) {
            Some(record) => {
                stats.records += 1;
                f(record);
            }
            None => stats.skipped += 1,
        }
    }
    Ok(Lines {
        end: from + complete as u64,
        stats,
        count,
        torn: complete < bytes.len(),
    })
}

fn header_line<R: Record>() -> Vec<u8> {
    format!(
        "{{\"format\":{},\"version\":{}}}\n",
        serde_json::Value::from(R::FORMAT),
        R::VERSION
    )
    .into_bytes()
}

fn decode<R: Record>(line: &[u8], version: u32) -> Option<R> {
    if version == R::VERSION {
        serde_json::from_slice(line).ok()
    } else {
        R::migrate(serde_json::from_slice(line).ok()?, version).ok()
    }
}

fn ends_with_newline(file: &mut File, len: u64) -> io::Result<bool> {
    file.seek(SeekFrom::Start(len.saturating_sub(1)))?;
    let mut last = [0u8];
    file.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atomic::write_state;

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct Note {
        n: u32,
    }

    impl Record for Note {
        const FORMAT: &'static str = "ned.test_notes";
        const VERSION: u32 = 2;

        fn migrate(v: serde_json::Value, from: u32) -> Result<Self, StoreError> {
            let old = v
                .get("old")
                .and_then(serde_json::Value::as_u64)
                .filter(|_| from == 1);
            old.and_then(|n| u32::try_from(n).ok())
                .map(|n| Note { n })
                .ok_or_else(|| StoreError::corrupt(Path::new(""), "not a version-1 note"))
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-journal-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn replayed(journal: &mut Journal<Note>) -> (Vec<u32>, ReplayStats) {
        let mut seen = Vec::new();
        let stats = journal.replay(|note| seen.push(note.n)).unwrap();
        (seen, stats)
    }

    #[test]
    fn a_tail_passes_over_its_own_appends_and_tells_a_replaced_file() {
        let dir = scratch("own");
        let path = dir.join("notes.jsonl");
        let mut mine = Journal::<Note>::open(path.clone()).unwrap();
        let mut other = Journal::<Note>::open(path.clone()).unwrap();
        mine.append(&Note { n: 1 }).unwrap();
        other.append(&Note { n: 2 }).unwrap();
        mine.append(&Note { n: 3 }).unwrap();
        let mut tailed = Vec::new();
        let read = mine.tail(|note| tailed.push(note.n)).unwrap();
        assert_eq!(tailed, [2], "only the other instance's record");
        assert!(!read.reset);
        assert_eq!(mine.lines(), 3, "its own lines count as read");

        for n in 10..20 {
            mine.append(&Note { n }).unwrap();
        }
        other.append(&Note { n: 99 }).unwrap();
        mine.append(&Note { n: 20 }).unwrap();
        assert_eq!(mine.own.lock().ranges.len(), 2, "adjacent appends share a range");
        tailed.clear();
        mine.tail(|note| tailed.push(note.n)).unwrap();
        assert_eq!(tailed, [99]);
        assert!(mine.own.lock().ranges.is_empty(), "read past");

        other.compact(|all| all).unwrap();
        tailed.clear();
        let read = mine.tail(|note| tailed.push(note.n)).unwrap();
        assert!(read.reset);
        let all: Vec<u32> = [1, 2, 3].into_iter().chain(10..21).chain([99]).collect();
        let mut sorted = tailed.clone();
        sorted.sort_unstable();
        let mut expected = all.clone();
        expected.sort_unstable();
        assert_eq!(sorted, expected);
        assert_eq!(read.stats.records, all.len());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn timestamps_outside_the_system_range_skip_only_the_offending_records() {
        use crate::JournalState;
        use crate::schema::{history::HistoryRecord, recent::RecentRecord};
        let dir = scratch("time");
        let path = dir.join("history.jsonl");
        let mut history = crate::schema::history::Histories::default();
        fs::write(
            &path,
            concat!(
                "{\"format\":\"ned.history\",\"version\":1}\n",
                "{\"h\":\"file\",\"v\":\"bad\",\"t\":18446744073709551615}\n",
                "{\"h\":\"file\",\"v\":\"good\",\"t\":2}\n"
            ),
        )
        .unwrap();
        let mut journal = Journal::<HistoryRecord>::open(path).unwrap();
        let stats = journal
            .replay(|r| {
                history.apply(r);
            })
            .unwrap();
        assert_eq!(
            stats,
            ReplayStats {
                records: 1,
                skipped: 1
            }
        );
        assert_eq!(history.newest("file").unwrap().value.as_ref(), "good");
        let path = dir.join("recent.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"format\":\"ned.recent_files\",\"version\":1}\n",
                "{\"p\":\"bad\",\"t\":18446744073709551615}\n",
                "{\"p\":\"good\"}\n"
            ),
        )
        .unwrap();
        let mut recent = Journal::<RecentRecord>::open(path).unwrap();
        assert_eq!(
            recent.replay(|r| assert_eq!(r.p, Path::new("good"))).unwrap(),
            stats
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_non_unicode_visit_cannot_block_the_rest_of_the_batch() {
        use crate::schema::recent::RecentRecord;
        use ned_platform::test_tools::{Scratch, not_unicode};

        let dir = Scratch::new("recent-encoding").unwrap();
        let mut journal = Journal::<RecentRecord>::open(dir.join("recent.jsonl")).unwrap();
        let visit = |name: &Path| RecentRecord::visit(name, std::time::UNIX_EPOCH);
        let good = visit(Path::new("good"));
        let escaped = visit(Path::new(&not_unicode("bad", "")));
        let mut batch = vec![escaped.clone(), good.clone()];
        journal.sync_settled(&mut batch, |_| {}, |_| {}).unwrap();
        assert_eq!(batch, [escaped, good]);
        let mut replayed = Vec::new();
        let stats = journal.replay(|r| replayed.push(r)).unwrap();
        assert_eq!(replayed, batch);
        assert_eq!(
            stats,
            ReplayStats {
                records: 2,
                skipped: 0
            }
        );
    }

    #[test]
    fn an_encoding_failure_discards_only_the_failed_record_and_its_partial_bytes() {
        use ned_platform::test_tools::{Scratch, not_unicode};

        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct RawPath {
            path: PathBuf,
        }

        impl Record for RawPath {
            const FORMAT: &'static str = "ned.test_paths";
            const VERSION: u32 = 1;
        }

        let dir = Scratch::new("path-encoding").unwrap();
        let mut journal = Journal::<RawPath>::open(dir.join("paths.jsonl")).unwrap();
        let bad = RawPath {
            path: not_unicode("bad", "").into(),
        };
        let good = || RawPath { path: "good".into() };
        let mut batch = vec![bad, good()];
        journal.sync_settled(&mut batch, |_| {}, |_| {}).unwrap();
        assert_eq!(batch, [good()]);
        let stats = journal.replay(|r| assert_eq!(r, good())).unwrap();
        assert_eq!(
            stats,
            ReplayStats {
                records: 1,
                skipped: 0
            }
        );
    }

    #[test]
    fn retry_writes_only_records_missing_after_a_short_batch() {
        let dir = scratch("short");
        let batch = [Note { n: 1 }, Note { n: 2 }, Note { n: 3 }];
        for limit in [0, 7, 8, 11, 15, 23] {
            let path = dir.join(format!("notes-{limit}.jsonl"));
            let mut j = Journal::<Note>::open(path.clone()).unwrap();
            j.replay(|_| {}).unwrap();
            let mut prefix = vec![0; limit];
            let lines = j.encode(&batch).unwrap();
            let err = j
                .append_batch(&mut prefix.as_mut_slice(), &lines, batch.len())
                .unwrap_err();
            ops::open_append(&path, STATE_FILE_MODE)
                .unwrap()
                .write_all(&prefix)
                .unwrap();
            let written = match err {
                StoreError::PartialAppend { written, .. } => written,
                StoreError::Io { .. } => 0,
                err => panic!("unexpected error {err}"),
            };
            assert_eq!(written, (limit + 1) / 8);
            assert_eq!(
                j.ends_unfinished(),
                limit % 8 == 7,
                "a newline owed after {limit} bytes"
            );
            j.sync(&batch[written..], |_| panic!("our own record")).unwrap();
            assert!(!j.ends_unfinished());
            assert_eq!(replayed(&mut j).0, [1, 2, 3], "after {limit} bytes");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_replacement_read_keeps_the_reset_for_the_retry() {
        let dir = scratch("retry-reset");
        for tail in [false, true] {
            let path = dir.join(format!("notes-{tail}.jsonl"));
            let mut j = Journal::<Note>::open(path.clone()).unwrap();
            j.sync(&[Note { n: 1 }], |_| {}).unwrap();
            write_state(&path, b"broken\n").unwrap();
            if tail {
                assert!(j.tail(|_| {}).is_err());
            } else {
                assert!(j.sync(&[], |_| {}).is_err());
            }
            // Repair the same inode. The failed read has not delivered a replacement.
            fs::write(
                &path,
                b"{\"format\":\"ned.test_notes\",\"version\":2}\n{\"n\":2}\n",
            )
            .unwrap();
            let mut seen = Vec::new();
            if tail {
                let read = j.tail(|r| seen.push(Seen::Record(r))).unwrap();
                assert!(read.reset);
            } else {
                j.sync(&[], |s| seen.push(s)).unwrap();
                assert_eq!(seen.remove(0), Seen::Reset);
            }
            assert_eq!(seen, [Seen::Record(Note { n: 2 })]);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn direct_append_checks_the_replacement_before_writing() {
        let dir = scratch("append-version");
        let path = dir.join("notes.jsonl");
        let j = Journal::<Note>::open(path.clone()).unwrap();
        for (format, version) in [("ned.test_notes", 3), ("other", 2), ("ned.test_notes", 1)] {
            let text = format!("{{\"format\":\"{format}\",\"version\":{version}}}\n");
            write_state(&path, text.as_bytes()).unwrap();
            assert!(j.append(&Note { n: 3 }).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        write_state(&path, b"").unwrap();
        j.append(&Note { n: 4 }).unwrap();
        assert_eq!(replayed(&mut Journal::open(path).unwrap()).0, [4]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn completing_a_valid_last_line_delivers_it_before_the_local_append() {
        let dir = scratch("complete-tail");
        let path = dir.join("notes.jsonl");
        let mut j = Journal::<Note>::open(path.clone()).unwrap();
        ops::open_append(&path, STATE_FILE_MODE)
            .unwrap()
            .write_all(br#"{"n":7}"#)
            .unwrap();
        let mut seen = Vec::new();
        let stats = j.sync(&[Note { n: 8 }], |s| seen.push(s)).unwrap();
        assert_eq!(seen, [Seen::Record(Note { n: 7 })]);
        assert_eq!(
            stats,
            ReplayStats {
                records: 1,
                skipped: 0
            }
        );
        assert_eq!(j.lines(), 2);
        assert_eq!(replayed(&mut j).0, [7, 8]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_torn_last_line_is_dropped_and_the_next_append_starts_a_new_line() {
        let dir = scratch("torn");
        let path = dir.join("notes.jsonl");
        let mut journal = Journal::<Note>::open(path.clone()).unwrap();
        journal.append(&Note { n: 1 }).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"n\":")
            .unwrap();
        let (seen, stats) = replayed(&mut journal);
        assert_eq!(seen, [1]);
        assert_eq!(
            stats,
            ReplayStats {
                records: 1,
                skipped: 0
            },
            "a torn tail is silent"
        );
        let stats = journal.sync(&[Note { n: 2 }], |_| {}).unwrap();
        assert_eq!(stats.skipped, 1, "under the lock the fragment is a dead writer's");
        journal.append(&Note { n: 3 }).unwrap();
        let (seen, stats) = replayed(&mut journal);
        assert_eq!(seen, [1, 2, 3]);
        assert_eq!(
            stats,
            ReplayStats {
                records: 3,
                skipped: 1
            }
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compaction_replaces_the_file_and_other_instances_notice() {
        let dir = scratch("compact");
        let path = dir.join("notes.jsonl");
        let mut first = Journal::<Note>::open(path.clone()).unwrap();
        let mut second = Journal::<Note>::open(path.clone()).unwrap();
        for n in 0..10 {
            first.append(&Note { n }).unwrap();
        }
        second.replay(|_| {}).unwrap();
        let stats = first
            .compact(|all| all.into_iter().filter(|note| note.n % 5 == 0).collect())
            .unwrap();
        assert_eq!(stats.records, 10);
        assert_eq!(first.lines(), 2);
        let mut seen = Vec::new();
        second.sync(&[Note { n: 99 }], |s| seen.push(s)).unwrap();
        assert_eq!(
            seen,
            [
                Seen::Reset,
                Seen::Record(Note { n: 0 }),
                Seen::Record(Note { n: 5 })
            ]
        );
        assert_eq!(replayed(&mut first).0, [0, 5, 99]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
