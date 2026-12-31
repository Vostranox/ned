// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::StreamExt;
use ned_base::{BatchLimits, BufferId, CancelToken, CpuPool, Prio, ScriptRef, ViewId};
use ned_core::buffer::{Buffer, BufferFlags};
use ned_core::command::args::cancellable;
use ned_core::files::visit::abbreviate;
use ned_core::files::{SizeFlavor, human_readable};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Value};
use ned_core::{CmdError, Cx, Editor};
use ned_match::FrecencyRanks;
use ned_platform::fs::{DirEntry, FileKind, Stat, Vfs};
use ned_platform::time::{self, Zone};

use super::fixed::StaticSource;
use super::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest, deliver};
use crate::history;
use crate::session::{self, SearchReport};

/// Limit each batch to one stream step so large listings yield to the core.
const BATCH: usize = BatchLimits::ITEMS.max_weight;
/// Maximum number of symlink targets checked concurrently.
const LINK_STATS: usize = 16;

/// File prompts show symlinks immediately and update directory links in place.
/// Directory prompts reserve the row until the target is confirmed.
pub struct FileSource {
    dir_only: bool,
}

impl FileSource {
    pub fn new(dir_only: bool) -> FileSource {
        FileSource { dir_only }
    }
}

impl Source for FileSource {
    fn name(&self) -> &str {
        "files"
    }

    fn reading(&self) -> Option<&'static str> {
        Some("Reading directory…")
    }

    fn category(&self) -> Category {
        Category::File
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        self.start_with(cx, req, sink, Vec::new())
    }
}

impl FileSource {
    /// Rank root methods with entries so a frequently picked directory can come first.
    pub(crate) fn start_with(
        &self,
        cx: &mut Cx<'_>,
        req: SourceRequest,
        sink: CandidateSink,
        extra: Vec<Candidate>,
    ) -> Result<(), CmdError> {
        let vfs = Arc::clone(&cx.services().vfs);
        let cpu = cx.services().cpu.clone();
        let core = cx.services().core.clone();
        let made = Made {
            dir_only: self.dir_only,
            ranks: Arc::new(history::frecency_ranks(&cx.services().store)),
            extra,
        };
        cx.spawn(TaskScope::Detached, "complete.files", move |task| {
            Box::pin(async move {
                let entries = match cancellable(&req.cancel, vfs.list_for_completion(&req.dir)).await {
                    Ok(Ok(entries)) => entries,
                    Ok(Err(err)) => {
                        if !matches!(
                            err.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) {
                            let why = format!("{}: {err}", abbreviate(&req.dir));
                            session::report(&core, &req.cancel, SearchReport::Failed(why));
                        }
                        Vec::new()
                    }
                    Err(_) => return,
                };
                let dir = req.dir;
                let dir_only = made.dir_only;
                let listing_dir = dir.clone();
                let Ok(PreparedListing {
                    batches,
                    links,
                    mut pending,
                }) = cpu
                    .run(Prio::Interactive, req.cancel.clone(), move |_| {
                        prepare_listing(&listing_dir, entries, made)
                    })
                    .await
                else {
                    return;
                };
                if !dir_only && !links.is_empty() {
                    let names = batches.iter().map(Vec::len).sum();
                    let _ = task.update(|cx| session::expect_file_names(cx, &req.cancel, names));
                }
                for rows in batches {
                    if !rows.is_empty() && sink.push(CandidateBatch(rows)).await.is_err() {
                        return;
                    }
                }
                let resolved = resolved_entries(&*vfs, &dir, links)
                    .filter(|entry| std::future::ready(entry.is_dir))
                    .ready_chunks(LINK_STATS);
                futures_util::pin_mut!(resolved);
                while let Ok(Some(listed)) = cancellable(&req.cancel, resolved.next()).await {
                    let rows = if dir_only {
                        listed
                            .into_iter()
                            .filter_map(|e| pending.remove(&dir.join(e.os_name())))
                            .collect()
                    } else {
                        let dir = dir.clone();
                        let Ok(rows) = cpu
                            .run(Prio::Interactive, req.cancel.clone(), move |_| {
                                let now = Clock::now();
                                listed
                                    .into_iter()
                                    .filter_map(|e| file_candidate("", &dir, e, false, now))
                                    .collect()
                            })
                            .await
                        else {
                            return;
                        };
                        rows
                    };
                    if sink.push(CandidateBatch(rows)).await.is_err() {
                        return;
                    }
                }
            })
        });
        Ok(())
    }
}

struct PreparedListing {
    batches: Vec<Vec<Candidate>>,
    links: Vec<DirEntry>,
    pending: std::collections::HashMap<PathBuf, Candidate>,
}

fn prepare_listing(dir: &Path, entries: Vec<DirEntry>, made: Made) -> PreparedListing {
    let dir_only = made.dir_only;
    let now = Clock::now();
    let mut links = Vec::new();
    let mut rows = made.extra;
    for entry in entries {
        let link = entry.stat.kind == FileKind::Symlink;
        if link {
            links.push(entry.clone());
        }
        let is_dir = entry.stat.kind == FileKind::Dir || (dir_only && link);
        if let Some(row) = file_candidate("", dir, Listed { entry, is_dir }, dir_only, now) {
            rows.push(row);
        }
    }
    let mut batches = presorted_batches(rows, &made.ranks);
    let mut pending = std::collections::HashMap::new();
    if dir_only && !links.is_empty() {
        // Reserve a place between runs of known directories for each unconfirmed link.
        let mut bucket = 0;
        for batch in &mut batches {
            batch.retain_mut(|row| {
                if row.key.is_some()
                    && let Some(Target::Dir(path)) = &row.target
                {
                    bucket += 1;
                    row.bucket = bucket;
                    pending.insert(path.clone(), row.clone());
                    bucket += 1;
                    false
                } else {
                    row.bucket = bucket;
                    true
                }
            });
        }
    }
    PreparedListing {
        batches,
        links,
        pending,
    }
}

pub(crate) struct Listed {
    entry: DirEntry,
    is_dir: bool,
}

impl Listed {
    pub(crate) fn is_dir(&self) -> bool {
        self.is_dir
    }

    pub(crate) fn os_name(&self) -> &std::ffi::OsStr {
        &self.entry.name
    }
}

pub(crate) struct Listing {
    /// What the candidates' texts start with (empty for the session's directory).
    pub(crate) shown: String,
    pub(crate) dir: PathBuf,
    pub(crate) listed: Vec<Listed>,
}

pub(crate) struct Made {
    pub(crate) dir_only: bool,
    pub(crate) ranks: Arc<FrecencyRanks>,
    pub(crate) extra: Vec<Candidate>,
}

/// Dangling symlinks count as files. Cancellation and listing failures both return `None`.
pub(crate) async fn list(vfs: &dyn Vfs, dir: &Path, cancel: &CancelToken) -> Option<Vec<Listed>> {
    listing(vfs, dir, cancel).await.ok()
}

/// `Err(None)` means cancellation.
async fn listing(
    vfs: &dyn Vfs,
    dir: &Path,
    cancel: &CancelToken,
) -> Result<Vec<Listed>, Option<std::io::Error>> {
    let entries = cancellable(cancel, vfs.list_for_completion(dir))
        .await
        .map_err(|_| None)?
        .map_err(Some)?;
    cancellable(cancel, resolved_entries(vfs, dir, entries).collect())
        .await
        .map_err(|_| None)
}

/// Resolves each entry independently so one slow link cannot hold ready names.
fn resolved_entries<'a>(
    vfs: &'a dyn Vfs,
    dir: &'a Path,
    entries: Vec<DirEntry>,
) -> impl futures_util::Stream<Item = Listed> + 'a {
    futures_util::stream::iter(entries)
        .map(move |entry| async move {
            let is_dir = match entry.stat.kind {
                FileKind::Dir => true,
                FileKind::Symlink => vfs
                    .stat(&dir.join(&entry.name))
                    .await
                    .is_ok_and(|s| s.kind == FileKind::Dir),
                _ => false,
            };
            Listed { entry, is_dir }
        })
        .buffer_unordered(LINK_STATS)
}

pub(crate) async fn deliver_listings(
    cpu: &CpuPool,
    listings: Vec<Listing>,
    made: Made,
    cancel: &CancelToken,
    sink: CandidateSink,
) {
    let job = cpu.run(Prio::Interactive, cancel.clone(), move |_| {
        // The first time zone lookup can read a file, so keep it on the CPU pool.
        let now = Clock::now();
        let dir_only = made.dir_only;
        let mut candidates = made.extra;
        candidates.extend(listings.into_iter().flat_map(|listing| {
            let Listing { shown, dir, listed } = listing;
            listed
                .into_iter()
                .filter_map(move |entry| file_candidate(&shown, &dir, entry, dir_only, now))
        }));
        presorted_batches(candidates, &made.ranks)
    });
    let Ok(batches) = job.await else {
        return;
    };
    for batch in batches {
        if sink.push(CandidateBatch(batch)).await.is_err() {
            return;
        }
    }
}

/// Only the display name may be lossy. The target keeps the exact path.
fn file_candidate(shown: &str, dir: &Path, entry: Listed, dir_only: bool, now: Clock) -> Option<Candidate> {
    let Listed { entry, is_dir } = entry;
    if dir_only && !is_dir {
        return None;
    }
    let name = entry.name.to_string_lossy();
    let path = dir.join(&entry.name);
    let key = (entry.stat.kind == FileKind::Symlink).then(|| format!("{path:?}"));
    let (text, target) = if is_dir {
        (format!("{shown}{name}/"), Target::Dir(path))
    } else {
        let target = Target::Location {
            file: FileRef::Path(path),
            at: LocPos::Byte(0),
            end: None,
        };
        (format!("{shown}{name}"), target)
    };
    let mut row = Candidate::new(text)
        .with_target(target)
        .with_annotation(file_annotation(&entry.stat, now));
    row.key = key.map(Arc::from);
    Some(row)
}

/// Rank the whole listing before splitting it. The feed can only rank one batch at a time.
fn presorted_batches(candidates: Vec<Candidate>, ranks: &FrecencyRanks) -> Vec<Vec<Candidate>> {
    let order = {
        let texts: Vec<&str> = candidates.iter().map(|c| &*c.text).collect();
        ranks.presort(&texts)
    };
    let mut slots: Vec<Option<Candidate>> = candidates.into_iter().map(Some).collect();
    let mut batches = Vec::new();
    let mut batch = Vec::with_capacity(BATCH.min(slots.len()));
    for k in order {
        let Some(candidate) = slots.get_mut(k as usize).and_then(Option::take) else {
            continue;
        };
        batch.push(candidate);
        if batch.len() == BATCH {
            batches.push(std::mem::replace(&mut batch, Vec::with_capacity(BATCH)));
        }
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    batches
}

fn file_annotation(stat: &Stat, now: Clock) -> String {
    format!(
        "{}  {:>7}  {:>12}",
        stat.mode_string(),
        human_readable(stat.len, SizeFlavor::Plain, ""),
        age(stat.mtime, now)
    )
}

const UNITS: [(&str, u64); 7] = [
    ("Y", 31_556_952),
    ("M", 2_629_746),
    ("w", 604_800),
    ("d", 86_400),
    ("h", 3_600),
    ("m", 60),
    ("s", 1),
];

const RELATIVE_AGE: u64 = 14 * 86_400;

#[derive(Clone, Copy)]
pub(crate) struct Clock {
    at: SystemTime,
    zone: &'static Zone,
}

impl Clock {
    /// Now, in the local zone. The first call in the process may read a zone file and belongs off the core.
    pub(crate) fn now() -> Clock {
        Clock {
            at: SystemTime::now(),
            zone: time::load_local(),
        }
    }
}

pub(crate) fn age(mtime: Option<SystemTime>, now: Clock) -> String {
    let Some(mtime) = mtime else {
        return String::new();
    };
    let secs = now.at.duration_since(mtime).map_or(0, |d| d.as_secs());
    if secs < RELATIVE_AGE {
        relative_age(secs)
    } else {
        absolute_date(mtime, now)
    }
}

fn relative_age(secs: u64) -> String {
    if secs == 0 {
        return "0s ago".to_owned();
    }
    let k = UNITS
        .iter()
        .position(|&(_, size)| secs >= size)
        .unwrap_or(UNITS.len() - 1);
    let (unit, size) = UNITS[k];
    let whole = secs / size;
    let rest = UNITS.get(k + 1).map(|&(small, small_size)| {
        let count = ((secs - whole * size) as f64 / small_size as f64).round() as u64;
        (count, small, small_size)
    });
    match rest {
        Some((count, _, step)) if count * step == size => relative_age((whole + 1) * size),
        Some((count, small, _)) if count > 0 => format!("{whole}{unit} {count}{small} ago"),
        _ => format!("{whole}{unit} ago"),
    }
}

fn absolute_date(mtime: SystemTime, now: Clock) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let local = |t: SystemTime| {
        let utc = time::unix_seconds(t);
        utc.saturating_add(i64::from(now.zone.offset_at(utc)))
    };
    let (secs, now_secs) = (local(mtime), local(now.at));
    let (year, month, day) = time::civil_from_days(secs.div_euclid(86_400));
    let month = MONTHS[usize::try_from(month - 1).unwrap_or(0) % 12];
    if time::civil_from_days(now_secs.div_euclid(86_400)).0 > year {
        format!(" {year} {month} {day:02}")
    } else {
        let minute = secs.rem_euclid(86_400) / 60;
        format!("{month} {day:02} {:02}:{:02}", minute / 60, minute % 60)
    }
}

pub struct BufferSource;

impl BufferSource {
    pub fn of(ed: &Editor, origin: ViewId) -> StaticSource {
        let current = ed.views.get(origin).map(|v| v.buffer);
        let named = |id: BufferId| -> Option<Candidate> {
            let b = ed.buffers.get(id)?;
            if b.props.is_internal() {
                return None;
            }
            Some(
                Candidate::new(Arc::clone(b.name()))
                    .with_target(Target::Buffer(id))
                    .with_annotation(buffer_annotation(ed, b)),
            )
        };
        let mut candidates: Vec<Candidate> = ed
            .buffers
            .iter()
            .map(|(id, _)| id)
            .filter(|id| Some(*id) != current)
            .filter_map(named)
            .collect();
        candidates.extend(current.and_then(named));
        StaticSource::new("buffers", Category::Buffer, candidates)
    }
}

/// A single flag fills both slots. A buffer that's both read-only and modified shows `%*-`.
fn buffer_annotation(ed: &Editor, b: &Buffer) -> String {
    let modified = b.unsaved_file();
    let read_only = b.flags.contains(BufferFlags::READ_ONLY);
    let flag = |first: (bool, char), second: (bool, char)| match (first, second) {
        ((true, c), _) | (_, (true, c)) => c,
        _ => '-',
    };
    let status = format!(
        "{}{}-",
        flag((read_only, '%'), (modified, '*')),
        flag((modified, '*'), (read_only, '%'))
    );
    let size = human_readable(
        u64::try_from(b.text().len()).unwrap_or(u64::MAX),
        SizeFlavor::Plain,
        "",
    );
    let mode: String = ed
        .reg
        .modes
        .get(b.major)
        .map(|def| def.name.chars().take(20).collect())
        .unwrap_or_default();
    let file = b.file.as_ref().map(|f| abbreviate(&f.path)).unwrap_or_default();
    format!("{status}  {size:>7}  {mode:<20}  {file}")
}

pub(crate) fn other_buffer(ed: &Editor, origin: ViewId) -> Option<Arc<str>> {
    let window = ed.views.get(origin)?;
    let current = window.buffer;
    window
        .history
        .previous
        .iter()
        .rev()
        .map(|e| e.buffer)
        .filter(|b| *b != current)
        .find_map(|b| ed.buffers.get(b))
        .map(|b| Arc::clone(b.name()))
}

pub struct ScriptSource {
    function: ScriptRef,
}

impl ScriptSource {
    pub fn new(function: ScriptRef) -> ScriptSource {
        ScriptSource { function }
    }
}

impl Source for ScriptSource {
    fn name(&self) -> &str {
        "script"
    }

    fn category(&self) -> Category {
        Category::Text
    }

    /// Call the script after releasing the editor borrow.
    fn start(&self, cx: &mut Cx<'_>, _req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let function = cx
            .editor()
            .reg
            .hooks
            .script_host
            .clone()
            .and_then(|host| host.function(&self.function))
            .ok_or_else(|| CmdError::user("The source's script function is gone"))?;
        cx.fire(
            &Callback::Script(function),
            Vec::new(),
            Some(Box::new(move |cx: &mut Cx<'_>, result| match result {
                Ok(value) => deliver(cx, sink, CandidateBatch(candidates_of(&value))),
                Err(err) => {
                    sink.close();
                    cx.editor().message(format!("The source failed: {err}"));
                }
            })),
        );
        Ok(())
    }
}

/// The candidates a script returned, from strings or `{text, annotation?, group?, file?}` tables.
pub(crate) fn candidates_of(value: &Value) -> Vec<Candidate> {
    let Value::List(items) = value else {
        return Vec::new();
    };
    items.iter().filter_map(candidate_of).collect()
}

fn candidate_of(item: &Value) -> Option<Candidate> {
    match item {
        Value::Str(text) => Some(Candidate::new(Arc::clone(text))),
        Value::Map(fields) => {
            let field = |name: &str| fields.get(name).and_then(Value::as_str).map(Arc::from);
            let mut candidate = Candidate::new(field("text")?);
            candidate.annotation = field("annotation");
            candidate.group = field("group");
            if let Some(path) = field("file") {
                candidate.target = Some(Target::Location {
                    file: FileRef::Path(PathBuf::from(&*path)),
                    at: LocPos::Byte(0),
                    end: None,
                });
            }
            Some(candidate)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unresolved_link_and_its_resolved_directory_share_one_row() {
        let entry = DirEntry {
            name: "sub".into(),
            stat: Stat {
                kind: FileKind::Symlink,
                ..Stat::default()
            },
            link_target: None,
        };
        let now = Clock {
            at: SystemTime::UNIX_EPOCH,
            zone: &time::UTC,
        };
        let row = |is_dir, dir_only| {
            file_candidate(
                "",
                Path::new("parent"),
                Listed {
                    entry: entry.clone(),
                    is_dir,
                },
                dir_only,
                now,
            )
        };
        let pending = row(false, false).unwrap();
        let resolved = row(true, false).unwrap();
        assert!(pending.key.is_some());
        assert_eq!(pending.key, resolved.key);
        assert_eq!((&*pending.text, &*resolved.text), ("sub", "sub/"));
        assert!(row(false, true).is_none());
        assert!(matches!(row(true, true).unwrap().target, Some(Target::Dir(_))));
    }
}
